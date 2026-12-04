//! Native Iced event-loop integration for the desktop executable.

mod github_workflow;
#[cfg(feature = "interaction-harness")]
mod interaction_harness;
pub(crate) mod worker_pool;

#[cfg(feature = "interaction-harness")]
pub use interaction_harness::*;

use parchmint_domain::encode_stable_id as stable_id_string;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    fmt,
    fs::File,
    hash::Hash,
    io::BufWriter,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use iced::widget::svg::Handle;
use iced::{
    Element, Event, Font, Length, Subscription, Task, Theme,
    advanced::subscription::{
        EventStream as SubscriptionEventStream, Hasher as SubscriptionHasher, Recipe, from_recipe,
    },
    event, font,
    futures::{SinkExt, StreamExt, channel::mpsc as futures_mpsc},
    keyboard, mouse,
    widget::{Space, column, container, opaque, row, stack, svg, text},
    window,
};
use parchmint_application::{ProjectPersistenceError, ReplacementEdit, ReplacementSelection};
use parchmint_design_system::production_icon_svg;
#[cfg(feature = "diagnostics")]
use parchmint_diagnostics as diagnostics;
use parchmint_editor_api::{
    AtomicBlockKind, BlockFormatKind, BlockId, CanonicalComment, CanonicalCommentAnchor,
    CanonicalCommentMessage, CanonicalDocumentLoad, CommentId, EditorAdapter,
    EditorCommand as AdapterEditorCommand, EditorCommandKind, EditorCommandOrigin, EditorRevision,
    EditorSelection, EventStream, InlineMarkKind, SharedEditorSession, StyleCatalogProjection,
    ViewId,
};
use parchmint_editor_iced::{
    EditorIcedAdapter, EditorViewport, MountedEditorBinding, MountedEditorBindingConfig,
    MountedEditorClipboardIntent, MountedEditorSession,
};
use parchmint_export_api::{ExportNumbering, ExportProgress, ExportProgressSink, ExportRunOptions};
use parchmint_history_api::HistoryCursor;
use parchmint_platform_api::{
    ClipboardContent, ClipboardFormats, PathDialog, PathDialogKind, SystemAppearance,
    UntrustedClipboardContent, WindowCapability,
};
use parchmint_preferences::{
    AppearanceMode, PreferenceChange, RecentProject as PreferenceRecentProject, ResolvedAppearance,
};
use parchmint_ui_api::{
    DictionaryRevision, ExportArtifactAction, ExportOperationToken, ExportOutcome, LanguageId,
    ProjectSaveKind, ProjectSessionCapability, ProjectSnapshot, ProjectUiPorts, ProjectUiProject,
    RevisionedTextRange, SpellcheckGeneration, SpellcheckPriority, SpellcheckRequest,
    SpellcheckResult,
};
use parchmint_workspace_state::{ProjectIdentity, WorkspaceSnapshot};

use crate::components::{semantic_button as button, semantic_text_input as text_input};

use crate::{
    DragDestination, EditorEffect, EditorPane, LauncherState, NewProjectDraft, Point,
    ProjectEffect, ProjectMessage, ProjectTask, ProjectTaskCompletion, ProjectTaskPayload,
    ProjectTaskTicket, ProjectWorkspace, RecentProject, RibbonDestination, SelectionGesture, Shell,
    ShellLayout, SpellingDecoration, SpellingMenu, SpellingMenuAction, SpellingMenuRequest,
    async_service_feeds::{
        AsyncServiceFeeds, BlockingServiceJob, DeletedPreviewResult, HistoryListResult,
        HistoryPreviewResult, RecoveryAcceptanceTicket, RecoveryAcceptedResult,
        RecoveryDiscardedResult, RecoveryReconcileResult, SearchBatchResult, SearchRequest,
        SearchStart, ServiceFeedError,
    },
    components::{self, ButtonKind, Interaction},
    design_tokens::{
        LAUNCHER_ACTION_ROW_HEIGHT, LAUNCHER_LAST_OPENED_ICON_SIZE, LAUNCHER_PROJECT_ICON_SIZE,
        LAUNCHER_PROJECT_LAST_OPENED_SIZE, LAUNCHER_PROJECT_NAME_SIZE, LAUNCHER_PROJECT_PATH_SIZE,
        LAUNCHER_SUBTITLE_SIZE, LAUNCHER_TITLE_SIZE, LAUNCHER_WORDMARK_SIZE, ParchMintTheme,
    },
    iced_editor_surface::{EditorCenterMessage, EditorHostSlots},
    iced_project_surface::{
        ProjectSurfaceMessage, SidebarPanel, native_project_surface as workspace_surface,
    },
    project_runtime::{
        EditorEffectCompletion, EditorRuntimeIntent, NativeProjectEffectExecutor,
        ProjectEffectCompletion, ProjectRuntimeError, ResolvedDocumentMount, canonical_load,
    },
};

const LAUNCHER_CAPABILITY: WindowCapability = WindowCapability::new(u64::MAX, 1);
const INSPECTOR_COMMIT_DELAY: Duration = Duration::from_millis(700);
/// A calm, immediately useful initial timeline. Older checkpoints remain
/// available through the explicit continuation rather than competing with the
/// current work as soon as History opens.
const HISTORY_PAGE_SIZE: usize = 20;

fn focus_window_decorations(id: window::Id, maximized: bool) -> Task<Message> {
    let decorations = window::toggle_decorations(id);
    if cfg!(target_os = "linux") && maximized {
        // Mutter needs a fresh maximize configure after changing client
        // decorations. On other platforms this visibly restores the window.
        decorations
            .chain(window::maximize(id, false))
            .chain(window::maximize(id, true))
    } else {
        decorations
    }
}

fn restore_search_scroll(workspace: &ProjectWorkspace) -> Task<Message> {
    if workspace.sidebar_surface() != crate::SidebarSurface::GlobalSearch {
        return Task::none();
    }
    iced::widget::operation::scroll_to(
        crate::HarnessTarget::GlobalSearchResults.id(),
        iced::widget::scrollable::AbsoluteOffset {
            x: 0.0,
            y: workspace.global_search().scroll_offset(),
        },
    )
}

fn reveal_outline_card(
    workspace: &mut ProjectWorkspace,
    layout: &ShellLayout,
    node_id: &str,
) -> Task<Message> {
    let width = (layout.requested_width().saturating_sub(32) as f32
        - crate::cards_layout::SCROLLBAR_GUTTER)
        .max(1.0);
    workspace
        .reveal_card(node_id, width)
        .map_or_else(Task::none, |y| {
            iced::widget::operation::scroll_to(
                crate::HarnessTarget::CardsList.id(),
                iced::widget::scrollable::AbsoluteOffset { x: 0.0, y },
            )
        })
}

fn worker_launch_failure(operation: &str, error: &dyn fmt::Display) -> String {
    format!("could not start {operation} worker: {error}")
}

/// Returns whether a keyboard event needs the window-wide fallback router.
///
/// The mounted editor and focused widgets receive ordinary text input directly.
/// Forwarding those events through the desktop reducer as well adds a complete
/// update turn for every typed scalar without producing a window-wide action.
fn routes_keyboard_event(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::ModifiersChanged(_)
            | keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(
                    keyboard::key::Named::ArrowUp
                        | keyboard::key::Named::ArrowDown
                        | keyboard::key::Named::ArrowLeft
                        | keyboard::key::Named::ArrowRight
                        | keyboard::key::Named::Enter
                        | keyboard::key::Named::Escape
                        | keyboard::key::Named::F2
                        | keyboard::key::Named::F6
                        | keyboard::key::Named::Tab,
                ),
                repeat: false,
                ..
            }
    )
}

fn runtime_event(event: Event, status: event::Status, window: window::Id) -> Option<Message> {
    (matches!(&event, Event::Keyboard(keyboard) if routes_keyboard_event(keyboard))
        || matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                | Event::Mouse(mouse::Event::CursorLeft)
                | Event::Window(window::Event::Resized(_))
                | Event::Window(window::Event::Focused)
                | Event::Window(window::Event::Unfocused)
        ))
    .then_some(Message::RuntimeEvent {
        window,
        event,
        accelerator_fallback: status == event::Status::Ignored,
    })
}

fn resize_event(event: Event, status: event::Status, window: window::Id) -> Option<Message> {
    matches!(
        event,
        Event::Mouse(mouse::Event::CursorMoved { .. })
            | Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
    )
    .then_some(Message::RuntimeEvent {
        window,
        event,
        accelerator_fallback: status == event::Status::Ignored,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeNewProjectRequest {
    pub title: String,
    pub destination: PathBuf,
    pub author: Option<String>,
}

/// A verification-only capture target owned by the native Iced driver.
///
/// This deliberately names production navigation state rather than any test
/// fixture. A project target therefore captures the window built from the
/// opened project's real services and snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCaptureTarget {
    Launcher,
    Project(RibbonDestination),
}

/// One explicitly authorized native render-target capture.
///
/// The driver requests a 1440 x 900 logical viewport and an Iced program
/// scale factor of two by default. The actual render target is always retained
/// unless a caller explicitly enables strict dimensions.
#[derive(Debug, Clone)]
pub struct NativeCaptureRequest {
    pub target: NativeCaptureTarget,
    pub appearance: ResolvedAppearance,
    pub output_path: PathBuf,
    pub exit_after_capture: bool,
    pub settled_frames: u8,
    logical_size: (u32, u32),
    scale: u32,
    required_size: Option<(u32, u32)>,
    completion: Arc<Mutex<Option<Result<NativeCapturePng, String>>>>,
}

impl NativeCaptureRequest {
    pub const LOGICAL_SIZE: (u32, u32) = (1440, 900);
    pub const SCALE: u32 = 2;
    pub const DEFAULT_PHYSICAL_SIZE: (u32, u32) = (
        Self::LOGICAL_SIZE.0 * Self::SCALE,
        Self::LOGICAL_SIZE.1 * Self::SCALE,
    );
    pub const DEFAULT_SETTLED_FRAMES: u8 = 3;

    pub fn new(
        target: NativeCaptureTarget,
        appearance: ResolvedAppearance,
        output_path: PathBuf,
    ) -> Result<Self, NativeDesktopError> {
        if !output_path.is_absolute() {
            return Err(NativeDesktopError::new(
                "native capture output must be an absolute, explicitly authorized path",
            ));
        }
        if output_path.exists() {
            return Err(NativeDesktopError::new(format!(
                "native capture output already exists: {}",
                output_path.display()
            )));
        }
        if output_path
            .extension()
            .is_none_or(|extension| extension != "png")
        {
            return Err(NativeDesktopError::new(
                "native capture output must have a .png extension",
            ));
        }
        Ok(Self {
            target,
            appearance,
            output_path,
            exit_after_capture: true,
            settled_frames: Self::DEFAULT_SETTLED_FRAMES,
            logical_size: Self::LOGICAL_SIZE,
            scale: Self::SCALE,
            required_size: None,
            completion: Arc::new(Mutex::new(None)),
        })
    }

    /// Configures the requested logical viewport and Iced program scale.
    pub fn configure_viewport(
        &mut self,
        logical_size: (u32, u32),
        scale: u32,
    ) -> Result<(), NativeDesktopError> {
        if logical_size.0 == 0 || logical_size.1 == 0 {
            return Err(NativeDesktopError::new(
                "native capture logical dimensions must be positive",
            ));
        }
        if !matches!(scale, 1 | 2) {
            return Err(NativeDesktopError::new(
                "native capture scale must be 1 or 2",
            ));
        }
        self.logical_size = logical_size;
        self.scale = scale;
        Ok(())
    }

    /// Makes the capture fail after writing when the actual render target does
    /// not match `size`. The default retains every successful screenshot.
    pub fn require_size(&mut self, size: Option<(u32, u32)>) -> Result<(), NativeDesktopError> {
        if size.is_some_and(|(width, height)| width == 0 || height == 0) {
            return Err(NativeDesktopError::new(
                "required native capture dimensions must be positive",
            ));
        }
        self.required_size = size;
        Ok(())
    }

    pub const fn logical_size(&self) -> (u32, u32) {
        self.logical_size
    }

    pub const fn scale(&self) -> u32 {
        self.scale
    }

    pub const fn requested_physical_size(&self) -> (u32, u32) {
        (
            self.logical_size.0 * self.scale,
            self.logical_size.1 * self.scale,
        )
    }

    fn validates_output(&self) -> Result<(), String> {
        if self.settled_frames == 0 {
            return Err("native capture requires at least one settled frame".to_owned());
        }
        if !self.output_path.is_absolute() {
            return Err(
                "native capture output must be an absolute, explicitly authorized path".to_owned(),
            );
        }
        if self.output_path.exists() {
            return Err(format!(
                "native capture output already exists: {}",
                self.output_path.display()
            ));
        }
        if self.logical_size.0 == 0 || self.logical_size.1 == 0 {
            return Err("native capture logical dimensions must be positive".to_owned());
        }
        if !matches!(self.scale, 1 | 2) {
            return Err("native capture scale must be 1 or 2".to_owned());
        }
        Ok(())
    }
}

/// One completed native PNG capture, including the physical render-target
/// dimensions reported by Iced.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeCapturePng {
    output_path: PathBuf,
    physical_size: (u32, u32),
}

/// One project window that was registered before the native loop started.
#[derive(Clone)]
pub struct NativeProjectWindow {
    pub project: PathBuf,
    pub window: WindowCapability,
    pub session: ProjectSessionCapability,
    pub project_ui: Option<ProjectUiProject>,
    pub editor: Option<Arc<EditorIcedAdapter>>,
}

impl NativeProjectWindow {
    /// Creates the production handoff with matching neutral and native editor
    /// capabilities for the same exact project session.
    pub fn typed(
        project: PathBuf,
        window: WindowCapability,
        project_ui: ProjectUiProject,
        editor: Arc<EditorIcedAdapter>,
    ) -> Self {
        Self {
            project,
            window,
            session: project_ui.session(),
            project_ui: Some(project_ui),
            editor: Some(editor),
        }
    }

    pub fn ports(&self) -> Option<&ProjectUiPorts> {
        self.project_ui.as_ref().map(|project| &project.ports)
    }

    pub fn editor_adapter(&self) -> Option<&Arc<EditorIcedAdapter>> {
        self.editor.as_ref()
    }
}

impl fmt::Debug for NativeProjectWindow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeProjectWindow")
            .field("project", &self.project)
            .field("window", &self.window)
            .field("session", &self.session)
            .field("has_project_ui", &self.project_ui.is_some())
            .field("has_native_editor", &self.editor.is_some())
            .finish()
    }
}

impl PartialEq for NativeProjectWindow {
    fn eq(&self, other: &Self) -> bool {
        self.project == other.project
            && self.window == other.window
            && self.session == other.session
    }
}

impl Eq for NativeProjectWindow {}

/// The result of routing a launcher project-open request through the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeProjectOpenResult {
    Opened(NativeProjectWindow),
    Focused(WindowCapability),
    Locked,
}

/// Desktop lifecycle callbacks invoked by native window interactions.
pub trait NativeDesktopCallbacks: Send + Sync {
    fn github_available(&self) -> bool {
        false
    }

    fn github_repositories(&self) -> Result<parchmint_ui_api::GitHubRepositoryList, String> {
        Err("GitHub is unavailable".into())
    }

    fn begin_github_authorization(
        &self,
    ) -> Result<parchmint_ui_api::GitHubDeviceAuthorization, String> {
        Err("GitHub authorization is unavailable".into())
    }

    fn finish_github_authorization(
        &self,
        _authorization: &parchmint_ui_api::GitHubDeviceAuthorization,
        _cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        Err("GitHub authorization is unavailable".into())
    }

    fn open_github_link(&self, _window: WindowCapability, _url: String) -> Result<(), String> {
        Err("Opening GitHub in your browser is unavailable".into())
    }

    fn github_creation_url(&self) -> Option<String> {
        None
    }

    fn github_installation_url(&self) -> String {
        "https://github.com/settings/installations".to_owned()
    }

    fn create_github_repository(
        &self,
        _name: String,
    ) -> Result<parchmint_ui_api::GitHubRepository, String> {
        Err("Creating a private repository from ParchMint is unavailable".into())
    }

    fn github_drafts(
        &self,
        _repository: parchmint_ui_api::GitHubRepositoryId,
    ) -> Result<Vec<parchmint_ui_api::GitHubDraft>, String> {
        Ok(Vec::new())
    }

    fn open_github_repository(
        &self,
        _repository: parchmint_ui_api::GitHubRepositoryId,
        _destination: PathBuf,
        _draft: Option<parchmint_history_api::CheckpointId>,
    ) -> Result<NativeProjectOpenResult, String> {
        Err("Opening from GitHub is unavailable".into())
    }

    fn connect_chatgpt_plan(
        &self,
        _window: parchmint_platform_api::WindowCapability,
        _expected: parchmint_preferences::AssistantPreferences,
        _account_key: Option<String>,
        _cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        Err("ChatGPT sign-in is unavailable".into())
    }
    fn retry_chatgpt_plan(
        &self,
        _expected: parchmint_preferences::AssistantPreferences,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        Err("ChatGPT plan retry is unavailable".into())
    }
    fn begin_chatgpt_disconnect(
        &self,
        _expected: parchmint_preferences::AssistantPreferences,
    ) -> Result<(), String> {
        Err("ChatGPT sign-out is unavailable".into())
    }
    fn disconnect_chatgpt_plan(
        &self,
        _expected: parchmint_preferences::AssistantPreferences,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        Err("ChatGPT sign-out is unavailable".into())
    }
    fn open_project(&self, project: PathBuf) -> Result<NativeProjectOpenResult, String>;
    fn close_project(&self, project: PathBuf) -> Result<(), String>;

    /// Releases a project that has no unsaved editor revision without creating
    /// a needless final checkpoint. Implementations may fall back to their
    /// full close path when they cannot distinguish a clean project.
    fn close_clean_project(&self, project: PathBuf) -> Result<(), String> {
        self.close_project(project)
    }

    fn create_project(
        &self,
        _request: NativeNewProjectRequest,
    ) -> Result<NativeProjectOpenResult, String> {
        Err("project creation is unavailable".to_owned())
    }

    fn choose_project_directory(
        &self,
        _window: WindowCapability,
        _title: &'static str,
    ) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    fn default_workspace(&self) -> Option<PathBuf> {
        None
    }

    fn open_default_workspace(&self) -> Result<NativeProjectOpenResult, String> {
        Err("default workspace is unavailable".into())
    }

    fn resume_last_project(&self) -> bool {
        false
    }

    fn recent_projects(&self) -> Result<Option<Vec<PreferenceRecentProject>>, String> {
        Ok(None)
    }

    fn keybindings(&self) -> parchmint_preferences::Keybindings {
        Default::default()
    }
    fn assistant_preferences(&self) -> parchmint_preferences::AssistantPreferences {
        Default::default()
    }
    fn configure_assistant(
        &self,
        _profile: parchmint_preferences::AssistantPreferences,
        _key: crate::AssistantSecretDraft,
        _session_only: bool,
        _remove_key: bool,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        Err("AI assistant settings are unavailable".into())
    }
    fn assistant_models(
        &self,
        _profile: parchmint_preferences::AssistantPreferences,
    ) -> Result<Vec<String>, String> {
        Err("Model listing is unavailable".into())
    }
    fn choose_assistant_model(
        &self,
        _expected: parchmint_preferences::AssistantPreferences,
        _model: String,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        Err("Model selection is unavailable".into())
    }
    fn set_keybindings(&self, _bindings: parchmint_preferences::Keybindings) -> Result<(), String> {
        Err("Shortcut settings are unavailable".into())
    }

    fn ui_zoom_percent(&self) -> u16 {
        100
    }
    fn set_ui_zoom(&self, _value: u16) -> Result<(), String> {
        Err("zoom settings are unavailable".into())
    }

    fn reduced_motion(&self) -> bool {
        false
    }

    fn set_reduced_motion(&self, _value: bool) -> Result<(), String> {
        Err("motion settings are unavailable".to_owned())
    }

    fn set_appearance(&self, _mode: AppearanceMode) -> Result<ResolvedAppearance, String> {
        Err("appearance settings are unavailable".to_owned())
    }

    /// Accepts an operating-system appearance event after the native driver
    /// has preserved its source ordering.
    fn system_appearance_changed(
        &self,
        _appearance: ResolvedAppearance,
    ) -> Result<Option<ResolvedAppearance>, String> {
        Ok(None)
    }

    /// Streams application preferences to the native windows.
    fn preference_changes(&self) -> Option<EventStream<PreferenceChange>> {
        None
    }

    /// Records the platform capability when this driver creates its native
    /// project window.
    fn project_window_created(&self, _window: WindowCapability) {}

    /// Retires the platform capability after this driver removes its native
    /// project window.
    fn project_window_destroyed(&self, _window: WindowCapability) {}
}

/// ParchMint-owned values supplied to the native Iced driver.
pub struct NativeDesktopStartup {
    pub appearance: ResolvedAppearance,
    pub appearance_mode: AppearanceMode,
    pub recent_projects: Vec<PreferenceRecentProject>,
    pub projects: Vec<NativeProjectWindow>,
    pub locked_project: Option<PathBuf>,
    /// Optional verification-only flow. This state is handled by the native
    /// driver and is never routed through product reducers.
    pub capture: Option<NativeCaptureRequest>,
    pub callbacks: Arc<dyn NativeDesktopCallbacks>,
}

/// A failure while creating or running the native desktop event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDesktopError {
    message: String,
}

impl NativeDesktopError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for NativeDesktopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for NativeDesktopError {}

/// Runs the native launcher and project windows until the user closes them.
pub fn run_native_desktop(startup: NativeDesktopStartup) -> Result<(), NativeDesktopError> {
    let capture_completion = startup
        .capture
        .as_ref()
        .map(|capture| Arc::clone(&capture.completion));
    let startup = Mutex::new(Some(startup));
    iced::daemon(
        move || {
            let startup = startup
                .lock()
                .expect("native desktop startup mutex poisoned")
                .take()
                .expect("native desktop may only boot once");
            NativeDesktop::boot(startup)
        },
        NativeDesktop::update,
        NativeDesktop::view,
    )
    .settings(iced::Settings {
        // Let the Windows compositor show the latest edit without an extra
        // application-side vsync wait. WGPU negotiates a supported mode.
        vsync: !cfg!(target_os = "windows"),
        ..iced::Settings::default()
    })
    .title(NativeDesktop::title)
    .theme(NativeDesktop::theme)
    .subscription(NativeDesktop::subscription)
    .scale_factor(|desktop, _| {
        desktop
            .capture
            .as_ref()
            .map_or(f32::from(desktop.ui_zoom_percent) / 100.0, |capture| {
                capture.request.scale() as f32
            })
    })
    .default_font(iced::Font::with_name("Source Sans 3"))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-Regular.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-Medium.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-Semibold.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-Bold.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-serif-4/SourceSerif4-Regular.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-serif-4/SourceSerif4-Bold.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-serif-4/SourceSerif4-It.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-serif-4/SourceSerif4-BoldIt.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-serif-4/SourceSerif4-Semibold.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-serif-4/SourceSerif4-SemiboldIt.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-It.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-BoldIt.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-MediumIt.ttf"
    ))
    .font(include_bytes!(
        "../assets/fonts/source-sans-3/SourceSans3-SemiboldIt.ttf"
    ))
    .run()
    .map_err(|error| NativeDesktopError::new(error.to_string()))?;
    if let Some(completion) = capture_completion {
        match completion
            .lock()
            .map_err(|_| NativeDesktopError::new("native capture completion mutex poisoned"))?
            .take()
        {
            Some(Ok(_)) => Ok(()),
            Some(Err(error)) => Err(NativeDesktopError::new(error)),
            None => Err(NativeDesktopError::new(
                "native desktop exited before the requested capture completed",
            )),
        }
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum Message {
    GitHub(window::Id, github_workflow::Action),
    GitHubFinished(window::Id, u64, github_workflow::JobResult),
    GitHubStatusTick,
    Shortcut {
        window: window::Id,
        command: &'static str,
    },
    ShortcutCaptured {
        window: window::Id,
        binding: Option<parchmint_preferences::Shortcut>,
    },
    KeybindingsFinished {
        bindings: parchmint_preferences::Keybindings,
        result: Result<(), String>,
    },
    WindowOpened(window::Id),
    CaptureFrameTick(window::Id),
    CaptureWake,
    AssistantHistoryTick,
    AssistantProgressTick,
    ResearchOriginalSaved {
        window: window::Id,
        capability: WindowCapability,
        session: parchmint_ui_api::ProjectSessionCapability,
        result: Result<bool, String>,
    },
    CaptureScreenshot(window::Screenshot),
    CaptureEncoded(Result<NativeCapturePng, String>),
    RuntimeEvent {
        window: window::Id,
        event: Event,
        accelerator_fallback: bool,
    },
    DismissContextMenus {
        window: window::Id,
    },
    FinishHierarchyDrag {
        window: window::Id,
    },
    DraftMounted {
        window: window::Id,
        pane: EditorPane,
        document: String,
        view: ViewId,
        mount_generation: u64,
        attempt: u64,
    },
    ContinueAssistantNavigation {
        window: window::Id,
        session: parchmint_ui_api::ProjectSessionCapability,
        document: String,
        interaction_generation: u64,
    },
    WorkspaceLoaded {
        window: window::Id,
        result: Result<Option<WorkspaceSnapshot>, String>,
    },
    WorkspacePersisted {
        result: Result<(), String>,
    },
    ToggleNotificationDrawer {
        window: window::Id,
    },
    ClearNotifications {
        window: window::Id,
    },
    DismissNotification {
        window: window::Id,
        notification_id: u64,
    },
    CloseRequested(window::Id),
    CloseProjectChooser,
    LinkActionFinished {
        window: window::Id,
        result: Result<(), String>,
    },
    RecentProjectsRefreshed(Result<Option<Vec<PreferenceRecentProject>>, String>),
    ShowNewProject,
    CancelNewProject,
    NewProjectTitleChanged(String),
    NewProjectDestinationChanged(String),
    ChooseOpenProject,
    ChooseNewProjectDestination,
    DirectoryChosen {
        create: bool,
        result: Result<Option<PathBuf>, String>,
    },
    OpenRecentProject(PathBuf),
    PreferencesChanged(parchmint_preferences::ApplicationPreferences),
    AssistantPlanFinished {
        retry: bool,
        expected: parchmint_preferences::AssistantPreferences,
        window: window::Id,
        session: ProjectSessionCapability,
        edit_generation: u64,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        profile: Option<parchmint_preferences::AssistantPreferences>,
        result: Box<Result<parchmint_preferences::AssistantPreferences, String>>,
    },
    AssistantSettingsFinished {
        window: window::Id,
        session: ProjectSessionCapability,
        edit_generation: u64,
        removing_key: bool,
        result: Result<parchmint_preferences::AssistantPreferences, String>,
    },
    AssistantModelsFinished {
        window: window::Id,
        session: ProjectSessionCapability,
        generation: u64,
        profile: parchmint_preferences::AssistantPreferences,
        result: Result<Vec<String>, String>,
    },
    AssistantModelSelected {
        window: window::Id,
        session: ProjectSessionCapability,
        expected: parchmint_preferences::AssistantPreferences,
        result: Result<parchmint_preferences::AssistantPreferences, String>,
    },
    AssistantFinished {
        window: window::Id,
        capability: WindowCapability,
        session: ProjectSessionCapability,
        tab: crate::AssistantDockTab,
        conversation_id: String,
        request_id: u64,
        result: Result<parchmint_ui_api::AssistantWorkflowResult, String>,
    },
    ZoomFinished {
        value: u16,
        result: Result<(), String>,
    },
    MotionFinished {
        value: bool,
        result: Result<(), String>,
    },
    CreateProject,
    ProjectOpenFinished {
        project: PathBuf,
        result: NativeTaskResult<NativeProjectOpenResult>,
    },
    ProjectSurface {
        window: window::Id,
        message: ProjectSurfaceMessage,
    },
    EditorProjectionPersisted {
        window: window::Id,
        session: ProjectSessionCapability,
        ticket: AutosaveTicket,
        result: NativeTaskResult<ProjectionRun<AutosaveCompletion, NativeTaskOutcome>>,
    },
    RecoveryProjectionPersisted {
        window: window::Id,
        session: ProjectSessionCapability,
        result: NativeTaskResult<ProjectionRun<(), NativeTaskOutcome>>,
    },
    ClipboardWriteFinished {
        window: window::Id,
        request: NativeClipboardRequest,
        result: Result<(), String>,
    },
    ClipboardReadFinished {
        window: window::Id,
        request: NativeClipboardRequest,
        result: Result<UntrustedClipboardContent, String>,
    },
    AutosaveTick(Instant),
    #[cfg(any(test, target_os = "linux"))]
    SystemAppearanceObserved(SystemAppearance),
    #[cfg(not(target_os = "linux"))]
    SystemThemeMode(iced::theme::Mode),
    SystemAppearanceChangedFinished {
        generation: u64,
        result: Result<Option<ResolvedAppearance>, String>,
    },
    #[cfg(target_os = "linux")]
    SystemAppearanceStreamFailed(String),
    SaveFinished {
        window: window::Id,
        session: ProjectSessionCapability,
        purpose: SavePurpose,
        result: NativeTaskResult<u64>,
    },
    ProjectEffectFinished {
        window: window::Id,
        mutation: Option<ProjectMutationTicket>,
        opening_document: Option<(String, u64)>,
        result: Result<ProjectEffectCompletion, ProjectRuntimeError>,
    },
    HistoryWorkflowFinished {
        window: window::Id,
        session: ProjectSessionCapability,
        mutation: ProjectMutationTicket,
        saved: AutosaveTicket,
        result: Result<ProjectionRun<ProjectEffectCompletion, ProjectRuntimeError>, String>,
    },
    EditorEffectFinished {
        window: window::Id,
        mutation: Option<OpaqueMutationToken>,
        target: Option<(EditorPane, u64)>,
        draft_mount: Option<(String, u64)>,
        result: Result<EditorEffectCompletion, ProjectRuntimeError>,
    },
    SpellcheckFinished {
        window: window::Id,
        ticket: NativeSpellcheckTicket,
        result: Result<Option<SpellcheckResult>, String>,
    },
    SearchFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        result: NativeTaskResult<Vec<SearchBatchResult>>,
    },
    HistoryFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        append: bool,
        result: NativeTaskResult<HistoryListResult>,
    },
    HistoryPreviewFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        result: NativeTaskResult<HistoryPreviewResult>,
    },
    HistoryMaintenanceFinished {
        window: window::Id,
        result: Result<parchmint_ui_api::HistoryMaintenanceStatus, String>,
    },
    HistoryReinitialized {
        window: window::Id,
        mutation: Option<OpaqueMutationToken>,
        result: Result<String, String>,
    },
    ExportDestinationChosen {
        window: window::Id,
        result: Result<Option<parchmint_platform_api::UntrustedPathSelection>, String>,
    },
    DeletedPreviewFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        result: NativeTaskResult<DeletedPreviewResult>,
    },
    ReplacementPreviewFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        result: Result<(), String>,
    },
    ReplacementApplyFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        mutation: OpaqueMutationToken,
        result: Box<Result<parchmint_ui_api::ProjectSnapshot, String>>,
    },
    ExportOperationStarted {
        window: window::Id,
        ticket: ProjectTaskTicket,
        operation: ExportOperationToken,
    },
    ExportProgressed {
        window: window::Id,
        ticket: ProjectTaskTicket,
        operation: ExportOperationToken,
        progress: ExportProgress,
    },
    ExportFinished {
        window: window::Id,
        ticket: ProjectTaskTicket,
        operation: Option<ExportOperationToken>,
        result: NativeTaskResult<ExportOutcome>,
    },
    ExportCancelFinished {
        window: window::Id,
        operation: ExportOperationToken,
        result: Result<parchmint_export_api::CancelOutcome, String>,
    },
    ExportArtifactActionFinished(Result<(), String>),
    RecoveryReconciled {
        window: window::Id,
        session: ProjectSessionCapability,
        ticket: ProjectTaskTicket,
        result: NativeTaskResult<RecoveryReconcileResult>,
    },
    RecoveryAccepted {
        window: window::Id,
        session: ProjectSessionCapability,
        ticket: ProjectTaskTicket,
        mutation: Option<OpaqueMutationToken>,
        result: NativeTaskResult<RecoveryAcceptedResult>,
    },
    RecoveryDiscarded {
        window: window::Id,
        session: ProjectSessionCapability,
        ticket: ProjectTaskTicket,
        mutation: Option<OpaqueMutationToken>,
        result: NativeTaskResult<RecoveryDiscardedResult>,
    },
    SelectDestination {
        window: window::Id,
        destination: RibbonDestination,
    },
    AppearanceSelected(AppearanceMode),
    AppearanceFinished {
        mode: AppearanceMode,
        result: Result<ResolvedAppearance, String>,
    },
    RetryClose(window::Id),
    ExitWithoutSaving(window::Id),
    FocusWindowState {
        window: window::Id,
        focused: bool,
        maximized: bool,
    },
    BeforeRightClick(window::Id),
    CancelClose(window::Id),
    ProjectCloseFinished {
        window: window::Id,
        result: Result<ProjectionRun<CloseCompletion>, String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryWorkflowAction {
    NamedSnapshot,
    Restore,
}

type NativeTaskResult<T> = Result<T, NativeTaskOutcome>;

/// Outcomes whose distinctions already change native task completion behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeTaskOutcome {
    StaleSession,
    Unavailable,
    Failed { message: String },
}

impl NativeTaskOutcome {
    fn from_persistence_error(operation: &'static str, error: ProjectPersistenceError) -> Self {
        match error {
            ProjectPersistenceError::StateUnavailable => Self::Unavailable,
            error => Self::failed(operation, "persistence", error.to_string()),
        }
    }

    fn from_service_error(operation: &'static str, error: ServiceFeedError) -> Self {
        #[cfg(feature = "diagnostics")]
        let category = match &error {
            ServiceFeedError::StaleSession { .. }
            | ServiceFeedError::StaleSearchGeneration { .. } => "stale-session",
            ServiceFeedError::InvalidIdentifier { .. } => "invalid-identifier",
            ServiceFeedError::InvalidServiceData { .. } => "invalid-service-data",
            ServiceFeedError::Service { .. } => "service",
            ServiceFeedError::NoRecoveryToAccept => "no-recovery-to-accept",
            ServiceFeedError::InvalidState { .. } => "invalid-state",
        };
        #[cfg(not(feature = "diagnostics"))]
        let _ = operation;
        let message = error.to_string();
        let outcome = match error {
            ServiceFeedError::StaleSession { .. }
            | ServiceFeedError::StaleSearchGeneration { .. } => Self::StaleSession,
            _ => Self::Failed {
                message: message.clone(),
            },
        };
        if matches!(outcome, Self::Failed { .. }) {
            #[cfg(feature = "diagnostics")]
            diagnostics::event!(
                diagnostics::Level::Error,
                "ui.native-task",
                "service task failed",
                &[("operation", operation), ("category", category)],
            );
        }
        outcome
    }

    fn failed(operation: &'static str, category: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        #[cfg(not(feature = "diagnostics"))]
        let _ = (operation, category);
        #[cfg(feature = "diagnostics")]
        diagnostics::event!(
            diagnostics::Level::Error,
            "ui.native-task",
            "worker task failed",
            &[("operation", operation), ("category", category)],
        );
        Self::Failed { message }
    }

    fn failure_message(self) -> Option<String> {
        match self {
            Self::StaleSession => None,
            Self::Unavailable => Some("The requested project service is unavailable.".to_owned()),
            Self::Failed { message } => Some(message),
        }
    }

    fn save_failure_message(self) -> Option<String> {
        match self {
            Self::StaleSession => None,
            Self::Unavailable => Some("Project saving is currently unavailable.".to_owned()),
            Self::Failed { message } => Some(message),
        }
    }

    fn for_current_session_save(self) -> Self {
        match self {
            Self::StaleSession => Self::Unavailable,
            outcome => outcome,
        }
    }
}

enum ExportWorkerEvent {
    Progress(ExportProgress),
    Finished(NativeTaskResult<ExportOutcome>),
}

struct NativeExportProgressSink {
    sender: futures_mpsc::UnboundedSender<ExportWorkerEvent>,
}

impl ExportProgressSink for NativeExportProgressSink {
    fn report(&self, progress: ExportProgress) {
        let _ = self
            .sender
            .unbounded_send(ExportWorkerEvent::Progress(progress));
    }
}

#[cfg(any(test, target_os = "linux"))]
fn streamed_appearance_subscription(
    mode: AppearanceMode,
    stream: fn() -> iced::futures::stream::BoxStream<'static, Message>,
) -> Subscription<Message> {
    if mode == AppearanceMode::System {
        Subscription::run(stream)
    } else {
        Subscription::none()
    }
}

#[cfg(target_os = "linux")]
fn linux_portal_appearance_events() -> iced::futures::stream::BoxStream<'static, Message> {
    use ashpd::desktop::settings::{ColorScheme, Settings};

    Box::pin(iced::stream::channel(1, async move |mut output| {
        let settings = match Settings::new().await {
            Ok(settings) => settings,
            Err(error) => {
                let _ = output
                    .send(Message::SystemAppearanceStreamFailed(format!(
                        "System appearance updates are unavailable: {error}"
                    )))
                    .await;
                return;
            }
        };
        let mut changes = match settings.receive_color_scheme_changed().await {
            Ok(changes) => changes,
            Err(error) => {
                let _ = output
                    .send(Message::SystemAppearanceStreamFailed(format!(
                        "System appearance updates are unavailable: {error}"
                    )))
                    .await;
                return;
            }
        };
        // Subscribe before reading so a change during the read is not lost.
        if let Ok(scheme) = settings.color_scheme().await {
            let appearance = match scheme {
                ColorScheme::PreferDark => Some(SystemAppearance::Dark),
                ColorScheme::PreferLight => Some(SystemAppearance::Light),
                ColorScheme::NoPreference => None,
            };
            if let Some(appearance) = appearance {
                let _ = output
                    .send(Message::SystemAppearanceObserved(appearance))
                    .await;
            }
        }
        while let Some(scheme) = changes.next().await {
            let appearance = match scheme {
                ColorScheme::PreferDark => Some(SystemAppearance::Dark),
                ColorScheme::PreferLight => Some(SystemAppearance::Light),
                ColorScheme::NoPreference => None,
            };
            if let Some(appearance) = appearance
                && output
                    .send(Message::SystemAppearanceObserved(appearance))
                    .await
                    .is_err()
            {
                break;
            }
        }
    }))
}

fn resolved_system_appearance(appearance: SystemAppearance) -> ResolvedAppearance {
    match appearance {
        SystemAppearance::Light => ResolvedAppearance::Light,
        SystemAppearance::Dark => ResolvedAppearance::Dark,
    }
}

/// Applies the platform's range/additive selection modifiers before an
/// Explorer pointer intent reaches the workspace reducer. Documents normally
/// open as temporary preview tabs, but a modifier gesture must only extend the
/// tree selection.
fn apply_hierarchy_pointer_modifiers(message: &mut ProjectMessage, modifiers: keyboard::Modifiers) {
    if let ProjectMessage::SelectAndToggleHierarchyExpanded(node_id) = message
        && (modifiers.shift() || modifiers.command())
    {
        *message = ProjectMessage::SelectHierarchy {
            node_id: node_id.clone(),
            gesture: if modifiers.shift() {
                SelectionGesture::ContiguousRange
            } else {
                SelectionGesture::Additive
            },
        };
    }
    if let ProjectMessage::PreviewHierarchyNode(node_id) = message
        && (modifiers.shift() || modifiers.command())
    {
        *message = ProjectMessage::SelectHierarchy {
            node_id: node_id.clone(),
            gesture: if modifiers.shift() {
                SelectionGesture::ContiguousRange
            } else {
                SelectionGesture::Additive
            },
        };
    }
    if let ProjectMessage::SelectHierarchy { gesture, .. }
    | ProjectMessage::BeginHierarchyDrag { gesture, .. } = message
        && *gesture == SelectionGesture::Replace
    {
        *gesture = if modifiers.shift() {
            SelectionGesture::ContiguousRange
        } else if modifiers.command() {
            SelectionGesture::Additive
        } else {
            SelectionGesture::Replace
        };
    }
}

#[derive(Debug, Clone)]
struct NativeClipboardRequest {
    capability: WindowCapability,
    project_session: ProjectSessionCapability,
    pane: EditorPane,
    view: ViewId,
    editor_session: SharedEditorSession,
    revision: EditorRevision,
    selection: EditorSelection,
    intent: MountedEditorClipboardIntent,
}

/// Distinguishes actionable failures from routine progress without parsing text.
#[derive(Clone)]
enum DesktopStatus {
    Error(String),
    Info(String),
}

impl std::ops::Deref for DesktopStatus {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Error(message) | Self::Info(message) => message,
        }
    }
}

pub(crate) struct NativeDesktop {
    assistant_preferences: parchmint_preferences::AssistantPreferences,
    ui_zoom_percent: u16,
    keybindings: parchmint_preferences::Keybindings,
    keybindings_busy: bool,
    appearance: ResolvedAppearance,
    appearance_mode: AppearanceMode,
    launcher: LauncherState,
    windows: BTreeMap<window::Id, NativeWindow>,
    project_windows: BTreeMap<WindowCapability, window::Id>,
    closing_windows: BTreeSet<window::Id>,
    close_failures: BTreeMap<WindowCapability, String>,
    opening_project: bool,
    creating_project: bool,
    github: github_workflow::Workflows,
    project_chooser: Option<window::Id>,
    status: Option<DesktopStatus>,
    callbacks: Arc<dyn NativeDesktopCallbacks>,
    preference_changes: Arc<
        Mutex<
            Option<futures_mpsc::UnboundedReceiver<parchmint_preferences::ApplicationPreferences>>,
        >,
    >,
    last_appearance_generation: u64,
    capture: Option<NativeCaptureState>,
}

struct PreferenceChangeSubscription {
    receiver: Arc<
        Mutex<
            Option<futures_mpsc::UnboundedReceiver<parchmint_preferences::ApplicationPreferences>>,
        >,
    >,
}

impl Recipe for PreferenceChangeSubscription {
    type Output = Message;

    fn hash(&self, state: &mut SubscriptionHasher) {
        std::any::TypeId::of::<Self>().hash(state);
        "native-preference-recent-projects".hash(state);
    }

    fn stream(
        self: Box<Self>,
        _input: SubscriptionEventStream,
    ) -> iced::futures::stream::BoxStream<'static, Message> {
        let receiver = self
            .receiver
            .lock()
            .expect("preference change receiver mutex poisoned")
            .take();
        match receiver {
            Some(receiver) => Box::pin(receiver.map(Message::PreferencesChanged)),
            None => Box::pin(iced::futures::stream::pending()),
        }
    }
}

fn preference_change_subscription(
    receiver: Arc<
        Mutex<
            Option<futures_mpsc::UnboundedReceiver<parchmint_preferences::ApplicationPreferences>>,
        >,
    >,
) -> Subscription<Message> {
    from_recipe(PreferenceChangeSubscription { receiver })
}

/// Ephemeral driver state for one native render capture. It intentionally has
/// no product message or reducer representation.
#[derive(Debug, Clone)]
struct NativeCaptureState {
    request: NativeCaptureRequest,
    window: Option<window::Id>,
    window_opened: bool,
    workspace_loaded: bool,
    destination_applied: bool,
    settled_frames: u8,
    screenshot_requested: bool,
}

enum NativeWindow {
    Launcher,
    Project(Box<NativeProjectState>),
}

struct PendingAssistantNavigation {
    source: Box<parchmint_assistant_api::ContextPassage>,
    draft: String,
    interaction_generation: u64,
}

/// Delay expensive full-history snapshots while typing, without postponing
/// continuous typing indefinitely. Explicit persistence boundaries bypass this.
#[derive(Default)]
struct AssistantHistoryDebounce {
    pending: bool,
    first_edit: Option<Instant>,
    deadline: Option<Instant>,
}

impl AssistantHistoryDebounce {
    fn schedule(&mut self, now: Instant) {
        self.pending = true;
        let first = *self.first_edit.get_or_insert(now);
        self.deadline =
            Some((now + Duration::from_millis(300)).min(first + Duration::from_secs(2)));
    }

    fn due(&self, now: Instant) -> bool {
        self.pending && self.deadline.is_some_and(|deadline| deadline <= now)
    }

    fn queued(&mut self) {
        *self = Self::default();
    }

    fn failed(&mut self) {
        // Keep the unsaved marker for explicit retry, but do not spin a timer
        // against a broken persistence service. The next edit starts a new burst.
        self.pending = true;
        self.first_edit = None;
        self.deadline = None;
    }

    fn flush<T>(&mut self, queue: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let result = queue();
        if result.is_ok() {
            self.queued();
        } else {
            self.failed();
        }
        result
    }
}

#[cfg(test)]
mod assistant_history_debounce_tests {
    use super::{AssistantHistoryDebounce, Duration, Instant, ProjectMessage, ProjectWorkspace};
    use crate::AssistantDockTab;

    #[test]
    fn hundred_typing_edits_take_one_snapshot_after_the_quiet_period() {
        let mut workspace = ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        let tab = AssistantDockTab::Ask;
        workspace.update(ProjectMessage::SelectAssistantTab(tab));
        let conversation_id = workspace.assistant_thread(tab).unwrap().id.clone();
        let mut debounce = AssistantHistoryDebounce::default();
        let start = Instant::now();
        let mut snapshots = Vec::new();
        for edit in 0..100 {
            let now = start + Duration::from_millis(edit * 10);
            workspace.update(ProjectMessage::SetAssistantDraft {
                tab,
                conversation_id: conversation_id.clone(),
                value: format!("Draft revision {edit}"),
            });
            debounce.schedule(now);
            if debounce.due(now) {
                debounce
                    .flush(|| {
                        snapshots.push(workspace.assistant_conversation_snapshot());
                        Ok(())
                    })
                    .unwrap();
            }
        }
        assert!(snapshots.is_empty(), "typing must not clone full history");
        assert!(!debounce.due(start + Duration::from_millis(1289)));
        assert!(debounce.due(start + Duration::from_millis(1290)));
        debounce
            .flush(|| {
                snapshots.push(workspace.assistant_conversation_snapshot());
                Ok(())
            })
            .unwrap();
        assert_eq!(snapshots.len(), 1);
        assert!(!debounce.pending);
        assert_eq!(debounce.deadline, None, "idle windows must stop waking");
        let mut reopened = ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        reopened
            .restore_assistant_conversations(snapshots.pop().unwrap())
            .unwrap();
        assert_eq!(
            reopened.assistant_thread(tab).unwrap().draft,
            "Draft revision 99"
        );
    }

    #[test]
    fn continuous_typing_snapshots_at_most_every_two_seconds() {
        let start = Instant::now();
        let mut debounce = AssistantHistoryDebounce::default();
        let mut snapshots = 0;
        for edit in 0..100 {
            let now = start + Duration::from_millis(edit * 50);
            debounce.schedule(now);
            if debounce.due(now) {
                debounce
                    .flush(|| {
                        snapshots += 1;
                        Ok(())
                    })
                    .unwrap();
            }
        }
        assert_eq!(snapshots, 2);
        assert!(debounce.due(start + Duration::from_millis(5250)));
        debounce
            .flush(|| {
                snapshots += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(snapshots, 3);
        assert!(!debounce.due(start + Duration::from_secs(60)));
    }

    #[test]
    fn explicit_flush_bypasses_delay_and_failed_queue_retains_retryable_draft() {
        let mut workspace = ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        let tab = AssistantDockTab::Ask;
        workspace.update(ProjectMessage::SelectAssistantTab(tab));
        let conversation_id = workspace.assistant_thread(tab).unwrap().id.clone();
        let start = Instant::now();
        let mut debounce = AssistantHistoryDebounce::default();
        workspace.update(ProjectMessage::SetAssistantDraft {
            tab,
            conversation_id,
            value: "Latest draft before leaving".into(),
        });
        debounce.schedule(start);
        assert!(!debounce.due(start));
        assert!(
            debounce
                .flush::<()>(|| Err("disk unavailable".into()))
                .is_err()
        );
        assert!(debounce.pending);
        assert_eq!(
            debounce.deadline, None,
            "failure must not cause an idle retry loop"
        );
        // Send, conversation switching, and close use this same unconditional
        // flush path, so a pending timer never hides the latest workspace state.
        let snapshot = debounce
            .flush(|| Ok(workspace.assistant_conversation_snapshot()))
            .unwrap();
        assert!(!debounce.pending);
        assert_eq!(snapshot.threads[0].draft, "Latest draft before leaving");
        let mut reopened = ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        reopened.restore_assistant_conversations(snapshot).unwrap();
        assert_eq!(
            reopened.assistant_thread(tab).unwrap().draft,
            "Latest draft before leaving"
        );
        debounce.schedule(start + Duration::from_secs(10));
        assert_eq!(
            debounce.deadline,
            Some(start + Duration::from_millis(10300))
        );
    }
}

struct NativeProjectState {
    project: NativeProjectWindow,
    shell: Shell,
    workspace: Option<Box<ProjectWorkspace>>,
    editor_hosts: EditorHostSlots,
    editor_bindings: BTreeMap<EditorPane, MountedEditorBinding>,
    mounted_documents: BTreeMap<EditorPane, parchmint_domain::DocumentId>,
    /// Detached tabs retain their process-local adapter session. Reopening a
    /// tab must never replace edits which have not reached project persistence
    /// with the stale document snapshot carried by a mount effect.
    retained_editor_sessions: BTreeMap<parchmint_domain::DocumentId, SharedEditorSession>,
    /// Changes when the author supersedes a pending assistant navigation.
    assistant_interaction_generation: u64,
    pending_assistant_navigation: Option<PendingAssistantNavigation>,
    assistant_history_debounce: AssistantHistoryDebounce,
    draft_initialization_succeeded: bool,
    draft_initialization_committed: bool,
    /// A created Explorer row must first be rendered before Iced can focus its
    /// inline text field. The surface consumes this one-shot request on show.
    pending_hierarchy_rename_focus: Option<String>,
    focus_titlebar_hidden: bool,
    pending_metadata_field_creation_focus: bool,
    /// Sidebar visibility before the author explicitly focuses a dual-pane
    /// comparison. The command restores exactly this state on its next use.
    effect_executor: Option<NativeProjectEffectExecutor>,
    synopsis_commits: SynopsisCommitQueue,
    deferred_inspector_commits: DeferredInspectorCommitQueue,
    notifications: Vec<WorkspaceNotification>,
    notification_drawer_open: bool,
    project_mutations: ProjectMutationState,
    opaque_mutations: OpaqueMutationState,
    service_feeds: Option<AsyncServiceFeeds>,
    recovery_acceptance: Option<RecoveryAcceptanceTicket>,
    active_export: Option<ExportOperationToken>,
    export_destination: Option<parchmint_platform_api::UntrustedPathSelection>,
    /// An export requested while a mounted editor has unsaved prose. The
    /// projection save completes before the exporter reads the project
    /// snapshot, so generated files never silently omit current writing.
    pending_export: Option<PendingExport>,
    autosave: AutosaveState,
    /// The most recent project-wide search entered while a mounted draft is
    /// being persisted. The search starts from the freshly indexed snapshot.
    pending_global_search: Option<SearchRequest>,
    next_spellcheck_generation: u64,
    spellcheck_generation: BTreeMap<ViewId, u64>,
    pending_spellchecks: BTreeMap<ViewId, Instant>,
    spelling_issues: BTreeMap<ViewId, Vec<NativeSpellingIssue>>,
    pending_spelling_menu: Option<NativeSpellingMenuContext>,
    spelling_menu: Option<SpellingMenu>,
    /// The native event subscription receives the same button press that a
    /// widget uses to open a context menu. Consume precisely that follow-up
    /// dismissal, then let every later press close the menu normally.
    suppress_next_context_menu_dismissal: bool,
    refresh_spellcheck_view: Option<ViewId>,
    modifiers: keyboard::Modifiers,
    resizing: Option<SidebarPanel>,
    pointer_down: bool,
    modal_focus: ModalFocus,
}

struct PendingExport {
    ticket: ProjectTaskTicket,
    ports: ProjectUiPorts,
    selection: parchmint_platform_api::UntrustedPathSelection,
    options: ExportRunOptions,
}

impl NativeProjectState {
    fn history_restore_is_busy(&self) -> bool {
        self.workspace.as_ref().is_some_and(|workspace| {
            matches!(
                workspace.modal(),
                Some(crate::ProjectModal::HistoryRestoring { .. })
            )
        })
    }

    fn next_timer_deadline(&self) -> Option<Instant> {
        let persistence = (!self.project_mutations.blocks_close()
            && !self.opaque_mutations.blocks_close())
        .then(|| self.autosave.next_deadline())
        .flatten();
        persistence
            .into_iter()
            .chain(self.assistant_history_debounce.deadline)
            .chain(self.pending_spellchecks.values().copied())
            .chain(
                self.deferred_inspector_commits
                    .pending
                    .values()
                    .map(|(due, _)| *due),
            )
            .chain(
                self.notifications
                    .iter()
                    .filter_map(|notification| notification.expires_at),
            )
            .min()
    }
}

fn deadline_ticks(deadline: &Instant) -> impl iced::futures::Stream<Item = Message> + use<> {
    iced::futures::stream::unfold(*deadline, |deadline| async move {
        tokio::time::sleep_until(deadline.into()).await;
        let now = Instant::now();
        // Successful work changes/removes the deadline and cancels this stream.
        // Retain the old retry cadence if a due operation cannot make progress.
        Some((Message::AutosaveTick(now), now + Duration::from_millis(250)))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotificationKind {
    Information,
    Error,
}

#[derive(Debug, Clone)]
struct WorkspaceNotification {
    id: u64,
    message: String,
    kind: NotificationKind,
    expires_at: Option<Instant>,
    requires_acknowledgement: bool,
    action_key: Option<String>,
}

impl WorkspaceNotification {
    fn information(message: impl Into<String>) -> Self {
        Self {
            id: next_workspace_notification_id(),
            message: message.into(),
            kind: NotificationKind::Information,
            expires_at: Some(Instant::now() + Duration::from_secs(5)),
            requires_acknowledgement: false,
            action_key: None,
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            id: next_workspace_notification_id(),
            message: message.into(),
            kind: NotificationKind::Error,
            expires_at: Some(Instant::now() + Duration::from_secs(5)),
            requires_acknowledgement: false,
            action_key: None,
        }
    }

    fn action_required(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            requires_acknowledgement: true,
            action_key: Some(key.into()),
            ..Self::error(message)
        }
    }
}

fn next_workspace_notification_id() -> u64 {
    static NEXT_NOTIFICATION_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_NOTIFICATION_ID.fetch_add(1, Ordering::Relaxed)
}

fn append_workspace_notification(
    notifications: &mut Vec<WorkspaceNotification>,
    notification: WorkspaceNotification,
) {
    const MAX_NOTIFICATIONS: usize = 50;
    if notification.requires_acknowledgement
        && let Some(index) = notifications.iter().position(|entry| {
            entry.requires_acknowledgement && entry.action_key == notification.action_key
        })
    {
        notifications.remove(index);
    }
    notifications.push(notification);
    while notifications.len() > MAX_NOTIFICATIONS {
        let Some(index) = notifications
            .iter()
            .position(|entry| !entry.requires_acknowledgement)
        else {
            break;
        };
        notifications.remove(index);
    }
}

fn draft_transfer_key(document: &str, text: &str) -> String {
    format!(
        "draft-transfer:{document}:{:?}",
        parchmint_project_format::ContentHash::of_bytes(text.as_bytes())
    )
}

fn draft_title(state: &NativeProjectState, document: &str) -> String {
    state
        .workspace
        .as_ref()
        .and_then(|workspace| {
            [EditorPane::Primary, EditorPane::Companion]
                .into_iter()
                .find_map(|pane| {
                    workspace
                        .editor()
                        .pane(pane)
                        .tabs()
                        .iter()
                        .find(|tab| tab.id() == document)
                        .map(|tab| tab.title().to_owned())
                })
        })
        .unwrap_or_else(|| "Draft".to_owned())
}

fn fail_draft_transfer(
    state: &mut NativeProjectState,
    document: &str,
    attempt: u64,
    loading: bool,
) {
    let Some(workspace) = state.workspace.as_mut() else {
        return;
    };
    if workspace.editor().draft_transfer_attempt(document) != Some(attempt)
        || (loading && !workspace.editor().initial_prose_pending(document))
    {
        return;
    }
    let Some(text) = workspace
        .editor()
        .scratch(document)
        .map(|content| content.text())
    else {
        return;
    };
    workspace.editor_mut().fail_draft_transfer(document);
    workspace.take_promoted_close(document);
    state.pending_assistant_navigation = None;
    state.autosave.close_after_save = false;
    let title = draft_title(state, document);
    append_workspace_notification(
        &mut state.notifications,
        WorkspaceNotification::action_required(
            draft_transfer_key(document, &text),
            format!("{title}: Couldn't save draft. Copy its text before discarding it."),
        ),
    );
    state.notification_drawer_open = true;
}

fn expire_workspace_notifications(notifications: &mut Vec<WorkspaceNotification>, now: Instant) {
    for notification in notifications.iter_mut() {
        if notification.kind == NotificationKind::Error
            && notification
                .expires_at
                .is_some_and(|deadline| deadline <= now)
        {
            notification.expires_at = None;
        }
    }
    notifications.retain(|notification| {
        notification.kind == NotificationKind::Error
            || notification
                .expires_at
                .is_some_and(|deadline| deadline > now)
    });
}

fn dismiss_workspace_notification(
    notifications: &mut Vec<WorkspaceNotification>,
    notification_id: u64,
) {
    notifications.retain(|notification| notification.id != notification_id);
}

fn project_effect_notification(effect: &ProjectEffect) -> Option<&'static str> {
    match effect {
        ProjectEffect::ImportResearch { .. } => Some("Saved research"),
        ProjectEffect::DeleteHierarchy(_) => Some("Moved item to Recently Deleted"),
        ProjectEffect::DiscardDraft(_) => Some("Discarded draft"),
        ProjectEffect::PasteCopiedSubtrees { .. } => Some("Copied item"),
        ProjectEffect::PasteCutSubtrees { .. } => Some("Moved item"),
        ProjectEffect::UndoProject => Some("Undid project change"),
        ProjectEffect::RedoProject => Some("Redid project change"),
        ProjectEffect::UpsertMetadataField(_) => Some("Saved metadata field"),
        ProjectEffect::ReorderMetadataField { .. } => Some("Reordered metadata fields"),
        ProjectEffect::DeleteMetadataField(_) => Some("Deleted metadata field"),
        ProjectEffect::UpsertStyle(_) => Some("Saved style"),
        ProjectEffect::UpdateDictionaryWord { .. } => Some("Updated project dictionary"),
        ProjectEffect::UpdateGlobalDictionaryWord { .. } => Some("Updated global dictionary"),
        ProjectEffect::DeleteStyle(_) => Some("Deleted style"),
        ProjectEffect::ApplyGlobalReplacement { .. } => Some("Replaced matches"),
        ProjectEffect::CreateNamedSnapshot(_) => Some("Created milestone"),
        ProjectEffect::RestoreHistory {
            scope: crate::HistoryRestoreScope::Document { .. },
            ..
        } => Some("Restored document version"),
        ProjectEffect::RestoreHistory { .. } => Some("Restored project version"),
        ProjectEffect::RestoreDeletedSubtree { .. } => Some("Restored deleted item"),
        ProjectEffect::SetProjectExportSettings(_) => Some("Saved export settings"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ProjectMutationTicket {
    effect: ProjectEffect,
    history_action: Option<HistoryWorkflowAction>,
    synopsis_commit: Option<SynopsisCommit>,
}

#[derive(Debug, Default)]
struct ProjectMutationState {
    active: Option<ProjectMutationTicket>,
    queued: VecDeque<ProjectMutationTicket>,
    failed_effect: Option<ProjectMutationTicket>,
    failed_save: Option<ProjectMutationTicket>,
}

impl ProjectMutationState {
    fn enqueue(&mut self, ticket: ProjectMutationTicket) -> Option<ProjectMutationTicket> {
        self.queued.push_back(ticket);
        None
    }

    fn succeed(&mut self, ticket: &ProjectMutationTicket) -> Option<ProjectMutationTicket> {
        if self.active.as_ref() != Some(ticket) {
            return None;
        }
        self.active = None;
        None
    }

    fn discard_active(&mut self, ticket: &ProjectMutationTicket) -> bool {
        if self.active.as_ref() != Some(ticket) {
            return false;
        }
        self.active = None;
        true
    }

    fn fail_effect(&mut self, ticket: ProjectMutationTicket) {
        if self.active.as_ref() == Some(&ticket) {
            self.active = None;
        }
        self.failed_effect = Some(ticket);
    }

    fn fail_save(&mut self, ticket: ProjectMutationTicket) {
        if self.active.as_ref() == Some(&ticket) {
            self.active = None;
        }
        self.failed_save = Some(ticket);
    }

    fn retry_failed_effect(&mut self) -> Option<ProjectMutationTicket> {
        if self.active.is_some() {
            return None;
        }
        self.active = self.failed_effect.take();
        self.active.clone()
    }

    fn retry_failed_save(&mut self) -> Option<ProjectMutationTicket> {
        if self.active.is_some() {
            return None;
        }
        self.active = self.failed_save.take();
        self.active.clone()
    }

    fn start_next(&mut self) -> Option<ProjectMutationTicket> {
        if self.active.is_some() {
            return None;
        }
        self.active = self.queued.pop_front();
        self.active.clone()
    }

    fn blocks_close(&self) -> bool {
        self.active.is_some()
            || self.failed_effect.is_some()
            || self.failed_save.is_some()
            || !self.queued.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OpaqueMutationKind {
    Replacement,
    ProjectDictionary,
    HistoryReinitialize,
    RecoveryAccept,
    RecoveryDiscard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct OpaqueMutationToken {
    sequence: u64,
    kind: OpaqueMutationKind,
}

type OpaqueMutationLaunch = dyn Fn(&NativeProjectState) -> Task<Message>;

struct PendingOpaqueMutation {
    token: OpaqueMutationToken,
    prior_projects: usize,
    launch: Arc<OpaqueMutationLaunch>,
}

#[derive(Default)]
struct OpaqueMutationState {
    next: u64,
    active: Option<PendingOpaqueMutation>,
    queued: VecDeque<PendingOpaqueMutation>,
    failed_effect: Option<PendingOpaqueMutation>,
    failed_save: Option<OpaqueMutationToken>,
}

impl OpaqueMutationState {
    fn begin(&mut self, kind: OpaqueMutationKind) -> OpaqueMutationToken {
        self.next = self.next.saturating_add(1);
        OpaqueMutationToken {
            sequence: self.next,
            kind,
        }
    }

    fn enqueue(
        &mut self,
        token: OpaqueMutationToken,
        prior_projects: usize,
        launch: impl Fn(&NativeProjectState) -> Task<Message> + 'static,
    ) {
        self.queued.push_back(PendingOpaqueMutation {
            token,
            prior_projects,
            launch: Arc::new(launch),
        });
    }

    fn finish(&mut self, token: OpaqueMutationToken) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.token == token)
        {
            self.active.take();
        }
        if self
            .failed_effect
            .as_ref()
            .is_some_and(|failed| failed.token == token)
        {
            self.failed_effect.take();
        }
        if self.failed_save == Some(token) {
            self.failed_save = None;
        }
    }

    fn discard_active(&mut self, token: OpaqueMutationToken) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.token == token)
        {
            self.active.take();
        }
    }

    fn fail_save(&mut self, token: OpaqueMutationToken) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.token == token)
        {
            self.active.take();
            self.failed_save = Some(token);
        }
    }

    fn fail_effect(&mut self, token: OpaqueMutationToken) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.token == token)
        {
            self.failed_effect = self.active.take();
        }
    }

    fn blocks_close(&self) -> bool {
        self.active.is_some()
            || !self.queued.is_empty()
            || self.failed_effect.is_some()
            || self.failed_save.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistentMutationLane {
    Project,
    Opaque(OpaqueMutationKind),
}

fn next_persistent_mutation_lane(
    projects: &ProjectMutationState,
    opaque: &OpaqueMutationState,
) -> Option<PersistentMutationLane> {
    if projects.active.is_some()
        || projects.failed_effect.is_some()
        || projects.failed_save.is_some()
        || opaque.active.is_some()
        || opaque.failed_effect.is_some()
        || opaque.failed_save.is_some()
    {
        return None;
    }
    if opaque
        .queued
        .front()
        .is_some_and(|pending| pending.prior_projects == 0)
    {
        return opaque
            .queued
            .front()
            .map(|pending| PersistentMutationLane::Opaque(pending.token.kind));
    }
    if !projects.queued.is_empty() {
        return Some(PersistentMutationLane::Project);
    }
    opaque
        .queued
        .front()
        .map(|pending| PersistentMutationLane::Opaque(pending.token.kind))
}

#[derive(Debug, Clone)]
enum PersistentMutationTerminal {
    ProjectSucceeded(ProjectMutationTicket),
    ProjectUnchanged(ProjectMutationTicket),
    ProjectDiscarded(ProjectMutationTicket),
    ProjectEffectFailed(ProjectMutationTicket),
    ProjectSaveFailed(ProjectMutationTicket),
    OpaqueSucceeded(OpaqueMutationToken),
    OpaqueDiscarded(OpaqueMutationToken),
    OpaqueSaveFailed(OpaqueMutationToken),
    OpaqueFailed(OpaqueMutationToken),
}

/// One user-visible Synopsis revision waiting for the native persistence lane.
///
/// Project commands are revisioned, so launching these independently lets two
/// keypresses race on the same captured snapshot. Keep one in flight and
/// coalesce a later draft for the same node until the snapshot is refreshed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SynopsisCommit {
    node_id: String,
    synopsis: String,
}

#[derive(Debug, Default)]
struct SynopsisCommitQueue {
    in_flight: Option<SynopsisCommit>,
    queued: VecDeque<SynopsisCommit>,
}

/// The Inspector reflects every keystroke immediately, while persistence waits
/// for a brief pause. This makes typing one user operation rather than a
/// sequence of durable project mutations and History checkpoints.
#[derive(Debug, Default)]
struct DeferredInspectorCommitQueue {
    pending: BTreeMap<String, (Instant, ProjectEffect)>,
}

impl DeferredInspectorCommitQueue {
    fn schedule(&mut self, effect: ProjectEffect, now: Instant) {
        self.pending.insert(
            Self::key_for(&effect),
            (now + INSPECTOR_COMMIT_DELAY, effect),
        );
    }

    fn take_due(&mut self, now: Instant) -> Vec<ProjectEffect> {
        let keys = self
            .pending
            .iter()
            .filter_map(|(key, (due, _))| (*due <= now).then_some(key.clone()))
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| self.pending.remove(&key).map(|(_, effect)| effect))
            .collect()
    }

    fn take_all(&mut self) -> Vec<ProjectEffect> {
        std::mem::take(&mut self.pending)
            .into_values()
            .map(|(_, effect)| effect)
            .collect()
    }

    fn key_for(effect: &ProjectEffect) -> String {
        match effect {
            ProjectEffect::CommitNodeTitle { node_id, .. } => format!("title:{node_id}"),
            ProjectEffect::CommitSynopsis { node_id, .. } => format!("synopsis:{node_id}"),
            ProjectEffect::CommitMetadataValue {
                node_id, field_id, ..
            } => format!("metadata:{node_id}:{field_id}"),
            ProjectEffect::UpsertMetadataField(definition) => {
                format!(
                    "metadata-definition:{}",
                    stable_id_string(definition.id.as_bytes())
                )
            }
            _ => unreachable!("only Inspector text effects may be deferred"),
        }
    }
}

impl SynopsisCommitQueue {
    fn enqueue(&mut self, commit: SynopsisCommit) -> Option<SynopsisCommit> {
        if let Some(queued) = self
            .queued
            .iter_mut()
            .find(|queued| queued.node_id == commit.node_id)
        {
            queued.synopsis = commit.synopsis;
        } else {
            self.queued.push_back(commit);
        }
        (self.in_flight.is_none())
            .then(|| self.start_next())
            .flatten()
    }

    fn finish(&mut self, completed: &SynopsisCommit, succeeded: bool) -> Option<SynopsisCommit> {
        if self.in_flight.as_ref() != Some(completed) {
            return None;
        }
        self.in_flight = None;
        if !succeeded {
            return None;
        }
        self.start_next()
    }

    fn retain_latest_failed(&mut self, failed: &SynopsisCommit) -> SynopsisCommit {
        let latest = self
            .queued
            .iter()
            .rev()
            .find(|queued| queued.node_id == failed.node_id)
            .cloned()
            .unwrap_or_else(|| failed.clone());
        self.queued
            .retain(|queued| queued.node_id != failed.node_id);
        latest
    }

    fn start_next(&mut self) -> Option<SynopsisCommit> {
        debug_assert!(self.in_flight.is_none());
        self.in_flight = self.queued.pop_front();
        self.in_flight.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModalFocus {
    Draft(usize),
    Discard,
    Cancel,
    Confirm,
}

impl ModalFocus {
    fn next(self) -> Self {
        match self {
            Self::Cancel => Self::Confirm,
            Self::Confirm | Self::Draft(_) | Self::Discard => Self::Cancel,
        }
    }

    fn id(self) -> iced::widget::Id {
        match self {
            Self::Discard => iced::widget::Id::new("draft-discard"),
            Self::Draft(0) => crate::HarnessTarget::DraftTitle.id(),
            Self::Draft(index) => iced::widget::Id::from(format!("draft-location-{}", index - 1)),
            Self::Cancel => crate::focus::modal_cancel_id(),
            Self::Confirm => crate::focus::modal_confirm_id(),
        }
    }
}

#[derive(Debug, Clone)]
struct NativeSpellcheckTicket {
    view: ViewId,
    editor_session: SharedEditorSession,
    document_id: parchmint_domain::DocumentId,
    revision: EditorRevision,
    generation: u64,
    request: SpellcheckRequest,
}

#[derive(Debug, Clone)]
struct NativeSpellingIssue {
    word: String,
    range: EditorSelection,
    suggestions: Vec<String>,
}

#[derive(Debug, Clone)]
struct NativeSpellingMenuContext {
    pane: EditorPane,
    view: ViewId,
    editor_session: SharedEditorSession,
    revision: EditorRevision,
    word: String,
    range: EditorSelection,
    comment_range: EditorSelection,
    comment_anchor_bounds: crate::Rect,
}

#[derive(Debug, Default)]
struct AutosaveState {
    first_dirty: Option<Instant>,
    last_edit: Option<Instant>,
    dirty_sessions: BTreeMap<SharedEditorSession, EditorRevision>,
    projected_sessions: BTreeMap<SharedEditorSession, EditorRevision>,
    save_in_flight: bool,
    recovery_projection_in_flight: bool,
    last_recovery_projection: Option<Instant>,
    close_after_save: bool,
    explicit_save_waiting: bool,
    retry_after: Option<Instant>,
}

impl AutosaveState {
    const IDLE_DELAY: Duration = Duration::from_secs(60);
    const CONTINUOUS_LIMIT: Duration = Duration::from_secs(300);
    /// Bound recovery work while retaining a recent, durable replay point for
    /// continuous typing between ordinary autosaves.
    const RECOVERY_PROJECTION_INTERVAL: Duration = Duration::from_secs(2);

    fn mark_dirty(&mut self, session: SharedEditorSession, revision: EditorRevision, now: Instant) {
        self.first_dirty.get_or_insert(now);
        self.last_edit = Some(now);
        self.dirty_sessions
            .entry(session)
            .and_modify(|current| *current = (*current).max(revision))
            .or_insert(revision);
    }

    fn should_save(&self, now: Instant) -> bool {
        !self.dirty_sessions.is_empty()
            && self.retry_after.is_none_or(|deadline| now >= deadline)
            && !self.save_in_flight
            && !self.recovery_projection_in_flight
            && self.first_dirty.is_some_and(|first| {
                now.saturating_duration_since(first) >= Self::CONTINUOUS_LIMIT
                    || self
                        .last_edit
                        .is_some_and(|last| now.saturating_duration_since(last) >= Self::IDLE_DELAY)
            })
    }

    fn should_capture_recovery(&self, now: Instant) -> bool {
        self.has_unprojected_edits()
            && self.retry_after.is_none_or(|deadline| now >= deadline)
            && !self.save_in_flight
            && !self.recovery_projection_in_flight
            && self.last_recovery_projection.is_none_or(|last| {
                now.saturating_duration_since(last) >= Self::RECOVERY_PROJECTION_INTERVAL
            })
    }

    fn has_unprojected_edits(&self) -> bool {
        self.dirty_sessions.iter().any(|(session, revision)| {
            self.projected_sessions
                .get(session)
                .is_none_or(|projected| projected < revision)
        })
    }

    fn next_deadline(&self) -> Option<Instant> {
        if self.dirty_sessions.is_empty()
            || self.save_in_flight
            || self.recovery_projection_in_flight
        {
            return None;
        }
        let save = self
            .first_dirty
            .map(|first| first + Self::CONTINUOUS_LIMIT)
            .into_iter()
            .chain(self.last_edit.map(|last| last + Self::IDLE_DELAY))
            .min();
        let recovery = self.has_unprojected_edits().then(|| {
            self.last_recovery_projection.map_or_else(
                || self.first_dirty.expect("dirty sessions have a timestamp"),
                |last| last + Self::RECOVERY_PROJECTION_INTERVAL,
            )
        });
        save.into_iter().chain(recovery).min().map(|deadline| {
            self.retry_after
                .map_or(deadline, |retry| deadline.max(retry))
        })
    }

    fn failed(&mut self) {
        self.retry_after = Some(Instant::now() + Self::IDLE_DELAY);
        self.explicit_save_waiting = false;
    }

    fn record_projected(
        &mut self,
        projected: impl IntoIterator<Item = (SharedEditorSession, EditorRevision)>,
    ) {
        for (session, revision) in projected {
            self.projected_sessions
                .entry(session)
                .and_modify(|current| *current = (*current).max(revision))
                .or_insert(revision);
        }
    }

    fn finish_save(&mut self, ticket: &AutosaveTicket) {
        self.retry_after = None;
        self.save_in_flight = false;
        self.dirty_sessions.retain(|session, current| {
            ticket
                .dirty_sessions
                .get(session)
                .is_none_or(|saved| *current > *saved)
        });
        if self.dirty_sessions.is_empty() {
            self.first_dirty = None;
            self.last_edit = None;
            self.last_recovery_projection = None;
        } else {
            self.first_dirty = Some(Instant::now());
        }
    }

    fn is_clean(&self) -> bool {
        !self.save_in_flight && self.dirty_sessions.is_empty()
    }

    fn requires_projection_save(&self, has_projection_plans: bool) -> bool {
        has_projection_plans || !self.is_clean()
    }

    fn reset_sessions(&mut self) {
        self.dirty_sessions.clear();
        self.projected_sessions.clear();
        self.first_dirty = None;
        self.last_edit = None;
        self.recovery_projection_in_flight = false;
        self.last_recovery_projection = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorProjectionPlan {
    session: SharedEditorSession,
    revision: EditorRevision,
}

#[derive(Debug, Clone)]
struct AutosaveTicket {
    dirty_sessions: BTreeMap<SharedEditorSession, EditorRevision>,
}

#[derive(Debug, Clone)]
enum SavePurpose {
    Untracked,
    ProjectMutation(ProjectMutationTicket),
    OpaqueMutation(OpaqueMutationToken),
}

#[derive(Debug, Clone)]
struct AutosaveCompletion {
    saved_revision: u64,
    snapshot: ProjectSnapshot,
}

#[derive(Debug, Clone)]
struct CloseCompletion {
    snapshot: Option<ProjectSnapshot>,
    result: Result<(), String>,
}

#[derive(Debug, Clone)]
struct ProjectionRun<T, E = String> {
    projected: BTreeMap<SharedEditorSession, EditorRevision>,
    result: Result<T, E>,
}

fn deduplicated_editor_sessions(
    mounted: impl IntoIterator<Item = SharedEditorSession>,
    retained: impl IntoIterator<Item = SharedEditorSession>,
) -> Vec<SharedEditorSession> {
    mounted
        .into_iter()
        .chain(retained)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn editor_projection_plans(
    adapter: &EditorIcedAdapter,
    sessions: impl IntoIterator<Item = SharedEditorSession>,
    projected: &BTreeMap<SharedEditorSession, EditorRevision>,
) -> Result<Vec<EditorProjectionPlan>, String> {
    sessions
        .into_iter()
        .map(|session| {
            let revision = adapter
                .revision(session.clone())
                .map_err(|error| error.to_string())?;
            Ok((projected.get(&session).copied() < Some(revision))
                .then_some(EditorProjectionPlan { session, revision }))
        })
        .filter_map(Result::transpose)
        .collect()
}

fn run_projection_sequence<T, E>(
    plans: &[EditorProjectionPlan],
    mut project: impl FnMut(&EditorProjectionPlan) -> Result<(), E>,
    finish: impl FnOnce() -> Result<T, E>,
) -> ProjectionRun<T, E> {
    let mut projected = BTreeMap::new();
    for plan in plans {
        if let Err(error) = project(plan) {
            return ProjectionRun {
                projected,
                result: Err(error),
            };
        }
        projected.insert(plan.session.clone(), plan.revision);
    }
    ProjectionRun {
        projected,
        result: finish(),
    }
}

fn snapshot_covers(candidate: &ProjectSnapshot, current: &ProjectSnapshot) -> bool {
    candidate.project.revision >= current.project.revision
        && current.document_summaries.iter().all(|document| {
            candidate
                .document_summaries
                .iter()
                .find(|candidate| candidate.document_id == document.document_id)
                .is_some_and(|candidate| candidate.revision >= document.revision)
        })
}

fn current_document_load(
    snapshot: &ProjectSnapshot,
    load: CanonicalDocumentLoad,
) -> Result<CanonicalDocumentLoad, String> {
    let newer = snapshot.document_summaries.iter().any(|document| {
        document.document_id == load.document_id && document.revision > load.revision
    }) || snapshot.documents.iter().any(|document| {
        document.document_id == load.document_id && document.revision > load.revision
    });
    if newer {
        canonical_load(snapshot, load.document_id).map_err(|error| error.to_string())
    } else {
        Ok(load)
    }
}

fn project_effect_requires_durability(effect: &ProjectEffect) -> bool {
    matches!(
        effect,
        ProjectEffect::SetContinuityDecision { .. }
            | ProjectEffect::ImportResearch { .. }
            | ProjectEffect::CreateHierarchy { .. }
            | ProjectEffect::CreateDraft { .. }
            | ProjectEffect::FileDraft { .. }
            | ProjectEffect::DeleteHierarchy(_)
            | ProjectEffect::DiscardDraft(_)
            | ProjectEffect::MoveHierarchy { .. }
            | ProjectEffect::PasteCopiedSubtrees { .. }
            | ProjectEffect::PasteCutSubtrees { .. }
            | ProjectEffect::UndoProject
            | ProjectEffect::RedoProject
            | ProjectEffect::CommitNodeTitle { .. }
            | ProjectEffect::CommitSynopsis { .. }
            | ProjectEffect::CommitMetadataValue { .. }
            | ProjectEffect::UpsertMetadataField(_)
            | ProjectEffect::ReorderMetadataField { .. }
            | ProjectEffect::DeleteMetadataField(_)
            | ProjectEffect::UpsertStyle(_)
            | ProjectEffect::UpdateDictionaryWord { .. }
            | ProjectEffect::DeleteStyle(_)
            | ProjectEffect::ApplyGlobalReplacement { .. }
            | ProjectEffect::CreateNamedSnapshot(_)
            | ProjectEffect::RestoreHistory { .. }
            | ProjectEffect::RestoreDeletedSubtree { .. }
            | ProjectEffect::SetProjectExportSettings(_)
    )
}

fn should_reconcile_refreshed_presentation(
    mutation: Option<&ProjectMutationTicket>,
    opaque_mutation: Option<OpaqueMutationToken>,
    has_later_mutations: bool,
) -> bool {
    (mutation.is_none() && opaque_mutation.is_none()) || !has_later_mutations
}

fn editor_effect_requires_durability(effect: &EditorEffect) -> bool {
    matches!(
        effect,
        EditorEffect::SpellingDictionaryAction {
            scope: crate::SpellingDictionaryScope::Project,
            ..
        }
    )
}

/// A spellcheck result is only useful once a word has a stable boundary.
/// Checking while the user is still extending the same word repeatedly walks
/// and decorates the entire visible block, which makes normal typing lag.
fn completes_spellcheck_word(message: &parchmint_editor_iced::MountedEditorMessage) -> bool {
    match message {
        parchmint_editor_iced::MountedEditorMessage::InsertText(text) => {
            text.chars().last().is_some_and(|character| {
                !character.is_alphanumeric() && character != '\'' && character != '’'
            })
        }
        parchmint_editor_iced::MountedEditorMessage::KeyCommand(
            parchmint_editor_iced::MountedEditorKeyCommand::SplitBlock
            | parchmint_editor_iced::MountedEditorKeyCommand::InsertSoftBreak,
        ) => true,
        _ => false,
    }
}

fn updates_comment_threads(command: &crate::EditorCommand) -> bool {
    matches!(
        command,
        crate::EditorCommand::CreateComment { .. }
            | crate::EditorCommand::ReplyToComment { .. }
            | crate::EditorCommand::SetCommentResolved { .. }
            | crate::EditorCommand::DeleteCommentThread { .. }
            | crate::EditorCommand::DeleteCommentMessage { .. }
            | crate::EditorCommand::EditCommentMessage { .. }
            | crate::EditorCommand::ReattachComment { .. }
            | crate::EditorCommand::ConvertCommentToDocument { .. }
    )
}

impl NativeDesktop {
    fn apply_ui_zoom(&mut self, value: u16) {
        let value = value.clamp(75, 150);
        if self.capture.is_none() && value != self.ui_zoom_percent {
            let ratio = f32::from(self.ui_zoom_percent) / f32::from(value);
            for window in self.windows.values_mut() {
                if let NativeWindow::Project(state) = window {
                    let layout = state.shell.layout_mut();
                    layout.resize_window(
                        (layout.requested_width as f32 * ratio).round() as u32,
                        (layout.requested_height as f32 * ratio).round() as u32,
                    );
                }
            }
        }
        self.ui_zoom_percent = value;
    }

    fn boot(startup: NativeDesktopStartup) -> (Self, Task<Message>) {
        let capture_error = startup
            .capture
            .as_ref()
            .and_then(|request| request.validates_output().err());
        let capture_valid = capture_error.is_none();
        let callbacks = startup.callbacks;
        crate::motion::set_reduced(callbacks.reduced_motion());
        crate::motion::set_capture(startup.capture.is_some());
        let (preference_change_sender, preference_changes) = futures_mpsc::unbounded();
        if let Some(changes) = callbacks.preference_changes() {
            std::thread::spawn(move || {
                for change in changes {
                    if preference_change_sender
                        .unbounded_send(change.snapshot.values)
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
        let mut desktop = Self {
            assistant_preferences: callbacks.assistant_preferences(),
            ui_zoom_percent: callbacks.ui_zoom_percent().clamp(75, 150),
            keybindings: callbacks.keybindings(),
            keybindings_busy: false,
            appearance: startup.appearance,
            appearance_mode: startup.appearance_mode,
            launcher: LauncherState::default(),
            windows: BTreeMap::new(),
            project_windows: BTreeMap::new(),
            closing_windows: BTreeSet::new(),
            close_failures: BTreeMap::new(),
            opening_project: false,
            creating_project: false,
            github: github_workflow::Workflows::default(),
            project_chooser: None,
            status: capture_error
                .clone()
                .or_else(|| {
                    startup
                        .locked_project
                        .map(|path| format!("Project is already open: {}", path.display()))
                })
                .map(DesktopStatus::Error),
            callbacks,
            preference_changes: Arc::new(Mutex::new(Some(preference_changes))),
            last_appearance_generation: 0,
            capture: capture_valid
                .then(|| {
                    startup.capture.map(|request| NativeCaptureState {
                        request,
                        window: None,
                        window_opened: false,
                        workspace_loaded: false,
                        destination_applied: false,
                        settled_frames: 0,
                        screenshot_requested: false,
                    })
                })
                .flatten(),
        };
        desktop
            .launcher
            .set_recent_projects(launcher_recent_projects(startup.recent_projects));
        let resume = startup.projects.is_empty()
            && desktop.status.is_none()
            && desktop.capture.is_none()
            && desktop.callbacks.resume_last_project();
        let tasks = if resume && !desktop.launcher.recent_projects().is_empty() {
            let path = PathBuf::from(desktop.launcher.recent_projects()[0].path());
            vec![desktop.route_project_open(path)]
        } else if resume && desktop.callbacks.default_workspace().is_some() {
            vec![desktop.route_default_workspace()]
        } else if startup.projects.is_empty() {
            vec![desktop.open_launcher_window()]
        } else {
            startup
                .projects
                .into_iter()
                .map(|project| desktop.open_project_window(project))
                .collect()
        };
        (desktop, Task::batch(tasks))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let focused_windows = self
            .windows
            .iter()
            .filter_map(|(&id, window)| match window {
                NativeWindow::Project(state)
                    if state.shell.destination() == RibbonDestination::Editor
                        && state.workspace.as_ref().is_some_and(|workspace| {
                            workspace.editor().expanded_pane().is_some()
                        }) =>
                {
                    Some(id)
                }
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        let task = self.update_inner(message);
        let decorations = self.windows.iter().filter_map(|(&id, window)| {
            let focused = matches!(window, NativeWindow::Project(state) if state.shell.destination() == RibbonDestination::Editor && state.workspace.as_ref().is_some_and(|workspace| workspace.editor().expanded_pane().is_some()));
            (focused != focused_windows.contains(&id)).then(|| window::is_maximized(id).map(move |maximized| Message::FocusWindowState { window: id, focused, maximized }))
        }).collect::<Vec<_>>();
        let task = if decorations.is_empty() {
            task
        } else {
            Task::batch(std::iter::once(task).chain(decorations))
        };
        for native in self.windows.values_mut() {
            let NativeWindow::Project(state) = native else {
                continue;
            };
            let Some(workspace) = state.workspace.as_mut() else {
                continue;
            };
            workspace.apply_appearance_mode(self.appearance_mode);
            workspace.apply_ui_zoom(self.ui_zoom_percent);
            workspace.shortcut_settings_mut().keybindings = self.keybindings.clone();
            workspace.shortcut_settings_mut().shortcuts_busy = self.keybindings_busy;
            let assistant = workspace.assistant_settings_mut();
            if assistant.saved_profile != self.assistant_preferences {
                let mut prior = assistant.saved_profile.clone();
                prior.model = self.assistant_preferences.model.clone();
                prior.ask_system_prompt = self.assistant_preferences.ask_system_prompt.clone();
                prior.research_system_prompt =
                    self.assistant_preferences.research_system_prompt.clone();
                if prior == self.assistant_preferences
                    && assistant.models_profile.as_ref() == Some(&assistant.saved_profile)
                {
                    assistant.models_profile = Some(self.assistant_preferences.clone());
                } else {
                    assistant.models.clear();
                    assistant.models_profile = None;
                    assistant.models_error = None;
                }
                assistant.saved_profile = self.assistant_preferences.clone();
            }
            if !assistant.dirty
                && !assistant.busy
                && assistant.profile != self.assistant_preferences
            {
                assistant.profile = self.assistant_preferences.clone();
                assistant.budget_draft = format!(
                    "{}.{:02}",
                    self.assistant_preferences.monthly_budget_cents / 100,
                    self.assistant_preferences.monthly_budget_cents % 100
                );
                assistant.warning_draft = format!(
                    "{}.{:02}",
                    self.assistant_preferences.warning_cents / 100,
                    self.assistant_preferences.warning_cents % 100
                );
                assistant.reset_draft = self.assistant_preferences.reset_day.to_string();
            }
            assistant.sync_system_prompt_editor();
            // Sessions own per-document focus, but keyboard input has one
            // owner across documents. A newly mounted Research pane must not
            // leave the previous document's retained Canvas accepting keys.
            for (&pane, binding) in &state.editor_bindings {
                if pane != workspace.editor().focused_pane()
                    && let Err(error) = binding.host().blur()
                {
                    self.status = Some(DesktopStatus::Error(error.to_string()));
                }
            }
            let scratch_focused = workspace
                .editor()
                .pane(workspace.editor().focused_pane())
                .active_document()
                .is_some_and(|id| workspace.editor().scratch(id).is_some());
            let marks = state
                .editor_bindings
                .get(&workspace.editor().focused_pane())
                .filter(|_| !scratch_focused)
                .and_then(|binding| {
                    state.project.editor_adapter().and_then(|adapter| {
                        adapter
                            .active_inline_marks(binding.session(), binding.view())
                            .ok()
                    })
                })
                .unwrap_or_default();
            if let Some(binding) = state
                .editor_bindings
                .get(&workspace.editor().focused_pane())
                .filter(|_| !scratch_focused)
                && let Some(adapter) = state.project.editor_adapter()
                && let Ok(id) = adapter.active_style(binding.session(), binding.view())
                && let Some(project) = &state.project.project_ui
            {
                let mut properties = project.snapshot.project.styles.resolved_properties(id);
                if let Ok(format) =
                    adapter.active_paragraph_format(binding.session(), binding.view())
                {
                    if let Some(alignment) = format.alignment {
                        properties.alignment = Some(alignment);
                    }
                    if let Some(percent) = format.line_spacing_percent {
                        properties.line_spacing = Some(f32::from(percent) / 100.0);
                    }
                }
                if let Ok(marks) = adapter.caret_inline_marks(binding.session(), binding.view()) {
                    use parchmint_editor_api::{InlineFontFamily, SemanticInlineMark};
                    for mark in marks {
                        match mark {
                            SemanticInlineMark::FontFamily(family) => {
                                properties.font_family = Some(
                                    match family {
                                        InlineFontFamily::Serif => "Source Serif 4",
                                        InlineFontFamily::SansSerif => "Source Sans 3",
                                        InlineFontFamily::Monospace => "Monospace",
                                    }
                                    .into(),
                                )
                            }
                            SemanticInlineMark::FontSize(size) => {
                                properties.font_size_points = Some(f32::from(size))
                            }
                            _ => {}
                        }
                    }
                }
                workspace.editor_mut().set_effective_style(properties);
                if let Some(style) = project.snapshot.project.styles.get(id) {
                    workspace
                        .editor_mut()
                        .update(crate::EditorMessage::SetActiveParagraphStyle(
                            style.display_name.clone(),
                        ));
                }
            } else if scratch_focused && let Some(project) = &state.project.project_ui {
                let id = parchmint_domain::StyleCatalog::body_id();
                workspace
                    .editor_mut()
                    .set_effective_style(project.snapshot.project.styles.resolved_properties(id));
                if let Some(style) = project.snapshot.project.styles.get(id) {
                    workspace
                        .editor_mut()
                        .update(crate::EditorMessage::SetActiveParagraphStyle(
                            style.display_name.clone(),
                        ));
                }
            }
            workspace.editor_mut().active_block_kind = state
                .editor_bindings
                .get(&workspace.editor().focused_pane())
                .filter(|_| !scratch_focused)
                .and_then(|binding| binding.host().active_block_kind());
            workspace.editor_mut().set_active_inline_marks(marks);
            for (&pane, &document) in &state.mounted_documents {
                let document_id = stable_id_string(document.as_bytes());
                if let Some(binding) = state.editor_bindings.get(&pane)
                    && let Some(adapter) = state.project.editor_adapter()
                    && let Ok((words, selected)) =
                        adapter.word_counts(binding.session(), binding.view())
                {
                    let manuscript = workspace
                        .explorer()
                        .node_id_for_document(&document_id)
                        .and_then(|node| workspace.explorer().section_id(node))
                        .is_some_and(|section| {
                            section
                                == stable_id_string(
                                    parchmint_domain::NodeId::manuscript_root().as_bytes(),
                                )
                        });
                    workspace.editor_mut().update_live_counts(
                        pane,
                        document_id,
                        words,
                        selected,
                        manuscript,
                    );
                }
                if !mount_matches_active_document(
                    workspace.editor().pane(pane).active_document(),
                    document,
                ) {
                    state.editor_hosts.insert(
                        pane,
                        crate::iced_editor_surface::EditorPaneSlot::state(
                            crate::iced_editor_surface::EditorCenterPaneState::Loading,
                        ),
                    );
                }
            }
        }
        task
    }

    fn update_inner(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::GitHub(window, action) => self.update_github(window, action),
            Message::GitHubFinished(window, job, result) => self.finish_github(window, job, result),
            Message::GitHubStatusTick => self.github_status_tick(),
            Message::WindowOpened(window) => {
                self.request_github_probe(window);
                if let Some(capture) = self
                    .capture
                    .as_mut()
                    .filter(|capture| capture.window == Some(window))
                {
                    capture.window_opened = true;
                    // The subsequent subscription ticks are deliberately used
                    // instead of sleeping in this update call: the event loop
                    // remains free to create, lay out, and render the window.
                }
                Task::none()
            }
            Message::CaptureFrameTick(window) => self.capture_after_settled_frame(window),
            Message::CaptureWake => Task::none(),
            Message::CaptureScreenshot(screenshot) => self.encode_capture(screenshot),
            Message::CaptureEncoded(result) => self.finish_capture(result),
            Message::RuntimeEvent {
                window,
                event,
                accelerator_fallback,
            } => self.runtime_event(window, event, accelerator_fallback),
            Message::DismissContextMenus { window } => self.dismiss_context_menus(window),
            Message::FinishHierarchyDrag { window } => {
                let hierarchy = self.update_project_surface(
                    window,
                    ProjectSurfaceMessage::Project(ProjectMessage::CommitHierarchyDrag),
                );
                let metadata = self.update_project_surface(
                    window,
                    ProjectSurfaceMessage::Project(ProjectMessage::CommitMetadataFieldDrag),
                );
                let tabs = self.update_project_surface(
                    window,
                    ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                        crate::EditorMessage::CommitTabDrag,
                    )),
                );
                Task::batch([hierarchy, metadata, tabs])
            }
            Message::DraftMounted {
                window,
                pane,
                document,
                view,
                mount_generation,
                attempt,
            } => {
                // The scratch editor can receive input after the mount was
                // scheduled. Transfer its latest contents, not the older copy.
                let Some(text) = (match self.windows.get(&window) {
                    Some(NativeWindow::Project(state)) => state
                        .workspace
                        .as_ref()
                        .and_then(|workspace| workspace.editor().scratch(&document))
                        .map(|content| content.text()),
                    _ => None,
                }) else {
                    return Task::none();
                };
                if !matches!(self.windows.get(&window), Some(NativeWindow::Project(state))
                    if state.workspace.as_ref().is_some_and(|workspace|
                        workspace.editor().draft_transfer_attempt(&document) == Some(attempt)))
                {
                    return Task::none();
                }
                let has_text = !text.is_empty();
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    state.draft_initialization_succeeded = false;
                    state.draft_initialization_committed = false;
                }
                let valid_mount = matches!(self.windows.get(&window),
                    Some(NativeWindow::Project(state)) if state.workspace.as_ref().is_some_and(|workspace| {
                        let current = workspace.editor().pane(pane);
                        current.active_document() == Some(document.as_str())
                            && current.view() == view
                            && current.mount_generation() == mount_generation
                            && workspace.editor().scratch(&document).is_some()
                            && workspace.editor().scratch_is_pending(&document)
                    }) && state.mounted_documents.get(&pane).is_some_and(|id|
                        stable_id_string(id.as_bytes()) == document)
                        && state.editor_bindings.get(&pane).is_some_and(|binding| binding.view() == view)
                );
                if !valid_mount {
                    let retry = if let Some(NativeWindow::Project(state)) =
                        self.windows.get_mut(&window)
                    {
                        state.pending_assistant_navigation = None;
                        state.autosave.close_after_save = false;
                        state
                            .workspace
                            .as_mut()
                            .and_then(|workspace| {
                                workspace.take_promoted_close(&document);
                                workspace.editor_mut().rearm_initial_prose(&document);
                                let current = workspace.editor().pane(pane);
                                (current.active_document() == Some(document.as_str())).then(|| {
                                    EditorEffect::MountDocument {
                                        pane,
                                        view: current.view(),
                                        document_id: document.clone(),
                                    }
                                })
                            })
                            .map(|effect| Self::editor_effect_tasks(window, state, vec![effect]))
                            .unwrap_or_else(Task::none)
                    } else {
                        Task::none()
                    };
                    self.closing_windows.remove(&window);
                    return retry;
                }
                let mut skipped_break = false;
                let (formats, formats_succeeded) = if let Some(NativeWindow::Project(state)) =
                    self.windows.get_mut(&window)
                    && let Some(workspace) = state.workspace.as_mut()
                    && valid_mount
                {
                    let mut effects = Vec::new();
                    for command in workspace.editor_mut().take_scratch_formats(&document) {
                        // The plain scratch buffer does not retain the break's
                        // position among later edits. Keep the prose intact
                        // rather than guessing where to put the break.
                        if has_text
                            && matches!(
                                command,
                                crate::FormattingCommand::SceneBreak
                                    | crate::FormattingCommand::PageBreak
                            )
                        {
                            skipped_break = true;
                            continue;
                        }
                        if let Some(command) = command.editor_command() {
                            effects.push(EditorEffect::Command { view, command });
                        } else if workspace.editor().focused_pane() == pane
                            && workspace.editor().pane(pane).active_document() == Some(&document)
                        {
                            // Link opens a popover instead of producing an editor
                            // command. Keep it when promoting an empty scratch tab.
                            effects.extend(
                                workspace
                                    .editor_mut()
                                    .update(crate::EditorMessage::OpenLinkEditor),
                            );
                        }
                    }
                    Self::editor_effect_tasks_checked(
                        window,
                        state,
                        effects,
                        Some((view, &document)),
                    )
                } else {
                    (Task::none(), false)
                };
                let input = if text.is_empty() || !valid_mount {
                    Task::none()
                } else {
                    self.update_project_surface_with_origin(
                        window,
                        ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Mounted {
                            pane,
                            view,
                            mount_generation,
                            message: parchmint_editor_iced::MountedEditorMessage::InsertText(text),
                        }),
                        true,
                    )
                };
                let input_succeeded = if !valid_mount {
                    false
                } else if has_text {
                    match self.windows.get_mut(&window) {
                        Some(NativeWindow::Project(state)) => state.draft_initialization_succeeded,
                        _ => false,
                    }
                } else {
                    true
                };
                let input_committed = valid_mount
                    && (!has_text
                        || matches!(
                            self.windows.get(&window),
                            Some(NativeWindow::Project(state)) if state.draft_initialization_committed
                        ));
                if input_committed
                    && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.editor_mut().finish_initial_prose(&document);
                    state.notifications.retain(|notice| {
                        !notice.action_key.as_deref().is_some_and(|key| {
                            key.starts_with(&format!("draft-transfer:{document}:"))
                        })
                    });
                }
                let (close_tab, close_window) = match self.windows.get_mut(&window) {
                    Some(NativeWindow::Project(state)) => (
                        state
                            .workspace
                            .as_mut()
                            .and_then(|workspace| workspace.take_promoted_close(&document)),
                        state.autosave.close_after_save,
                    ),
                    _ => (None, false),
                };
                let closing = close_window || close_tab.is_some();
                if skipped_break || !formats_succeeded || !input_succeeded {
                    if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                        state.autosave.close_after_save = false;
                        if input_succeeded && formats_succeeded {
                            let title = state
                                .workspace
                                .as_ref()
                                .and_then(|workspace| {
                                    workspace
                                        .editor()
                                        .pane(pane)
                                        .tabs()
                                        .iter()
                                        .find(|tab| tab.id() == document)
                                        .map(|tab| tab.title().to_owned())
                                })
                                .unwrap_or_else(|| "Draft".to_owned());
                            append_workspace_notification(
                                &mut state.notifications,
                                WorkspaceNotification::action_required(
                                    format!("unplaced-breaks:{document}"),
                                    format!(
                                        "{title}: Breaks weren't added. Add them in the editor."
                                    ),
                                ),
                            );
                        }
                        if !input_committed {
                            fail_draft_transfer(state, &document, attempt, false);
                        } else if !formats_succeeded {
                            append_workspace_notification(
                                &mut state.notifications,
                                WorkspaceNotification::action_required(
                                    format!("unapplied-format:{document}"),
                                    "Some draft formatting wasn't applied. Check the document."
                                        .to_owned(),
                                ),
                            );
                        }
                    }
                    self.closing_windows.remove(&window);
                }
                if (skipped_break || !formats_succeeded || !input_succeeded)
                    && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                {
                    state.pending_assistant_navigation = None;
                    if let Some(workspace) = state.workspace.as_mut()
                        && matches!(workspace.assistant_return(),
                            Some(crate::project_workspace::AssistantReturnLocation::Scratch { tab_id }) if tab_id == &document)
                    {
                        workspace.clear_assistant_return();
                    }
                }
                let close = if skipped_break || !formats_succeeded || !input_succeeded {
                    Task::none()
                } else if close_window {
                    self.continue_close_window(window)
                } else if let Some((pane, document_id)) = close_tab {
                    self.update_project_surface(
                        window,
                        ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                            crate::EditorMessage::CloseTab { pane, document_id },
                        )),
                    )
                } else {
                    Task::none()
                };
                let continuation = match self.windows.get(&window) {
                    Some(NativeWindow::Project(state))
                        if !closing && !skipped_break && formats_succeeded && input_succeeded =>
                    {
                        state
                            .pending_assistant_navigation
                            .as_ref()
                            .filter(|pending| pending.draft == document)
                            .map(|pending| {
                                Task::done(Message::ContinueAssistantNavigation {
                                    window,
                                    session: state.project.session,
                                    document,
                                    interaction_generation: pending.interaction_generation,
                                })
                            })
                            .unwrap_or_else(Task::none)
                    }
                    _ => Task::none(),
                };
                Task::batch([formats, input, close, continuation])
            }
            Message::ContinueAssistantNavigation {
                window,
                session,
                document,
                interaction_generation,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session
                    || !state
                        .pending_assistant_navigation
                        .as_ref()
                        .is_some_and(|pending| {
                            pending.draft == document
                                && pending.interaction_generation == interaction_generation
                        })
                {
                    return Task::none();
                }
                let Some(pending) = state.pending_assistant_navigation.take() else {
                    return Task::none();
                };
                if pending.interaction_generation != state.assistant_interaction_generation
                    || !state.workspace.as_ref().is_some_and(|workspace| {
                        workspace
                            .editor()
                            .pane(EditorPane::Primary)
                            .active_document()
                            == Some(document.as_str())
                            && !workspace.editor().scratch_is_pending(&document)
                            && workspace.assistant_source_is_current(&pending.source)
                    })
                {
                    return Task::none();
                }
                let Some(location) = Self::capture_assistant_return(state) else {
                    return Task::none();
                };
                if !matches!(
                    location,
                    crate::project_workspace::AssistantReturnLocation::Document { .. }
                ) {
                    return Task::none();
                }
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.upgrade_assistant_scratch_return(location);
                }
                self.update_project_surface(
                    window,
                    ProjectSurfaceMessage::Project(ProjectMessage::OpenAssistantPassage(
                        pending.source,
                    )),
                )
            }
            Message::WorkspaceLoaded { window, result } => {
                if let Some(capture) = self
                    .capture
                    .as_mut()
                    .filter(|capture| capture.window == Some(window))
                {
                    capture.workspace_loaded = true;
                    capture.destination_applied = false;
                    capture.settled_frames = 0;
                }
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let effects = match result {
                    Ok(Some(snapshot)) => {
                        state.shell.layout_mut().restore_panes(
                            snapshot.layout.explorer_width,
                            snapshot.layout.inspector_width,
                            !snapshot.layout.explorer_collapsed,
                            !snapshot.layout.inspector_collapsed,
                        );
                        if let Some(workspace) = state.workspace.as_mut() {
                            let destination = workspace.apply_workspace_snapshot(&snapshot);
                            state.shell.select_destination(destination);
                        }
                        match Self::restored_workspace_effects(state) {
                            Ok(effects) => effects,
                            Err(error) => {
                                self.status = Some(DesktopStatus::Error(format!(
                                    "Restored editor views could not be remounted: {error}"
                                )));
                                Vec::new()
                            }
                        }
                    }
                    Ok(None) => Vec::new(),
                    Err(error) => {
                        self.status = Some(DesktopStatus::Error(format!(
                            "Workspace layout could not be restored: {error}"
                        )));
                        Vec::new()
                    }
                };
                Self::project_effect_tasks(
                    window,
                    state.effect_executor.clone(),
                    effects,
                    state.workspace.as_deref(),
                )
            }
            Message::WorkspacePersisted { result } => {
                if let Err(error) = result {
                    self.status = Some(DesktopStatus::Error(format!(
                        "Workspace layout could not be saved: {error}"
                    )));
                }
                Task::none()
            }
            Message::ToggleNotificationDrawer { window } => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    state.notification_drawer_open = !state.notification_drawer_open;
                }
                Task::none()
            }
            Message::ClearNotifications { window } => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    state.notifications.retain(|notification| {
                        notification
                            .action_key
                            .as_deref()
                            .is_some_and(|key| key.starts_with("draft-transfer:"))
                    });
                    state.notification_drawer_open = !state.notifications.is_empty();
                }
                Task::none()
            }
            Message::DismissNotification {
                window,
                notification_id,
            } => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    let key = state
                        .notifications
                        .iter()
                        .find(|notice| notice.id == notification_id)
                        .and_then(|notice| notice.action_key.clone());
                    let draft = key
                        .as_deref()
                        .and_then(|key| key.strip_prefix("draft-transfer:"))
                        .and_then(|rest| rest.split_once(':'))
                        .map(|(document, _)| document.to_owned());
                    let title = draft
                        .as_deref()
                        .map(|document| draft_title(state, document));
                    if let Some(document) = draft.as_deref()
                        && state.workspace.as_ref().is_some_and(|workspace| {
                            ![EditorPane::Primary, EditorPane::Companion]
                                .into_iter()
                                .any(|pane| {
                                    workspace.editor().pane(pane).active_document()
                                        == Some(document)
                                })
                        })
                    {
                        if let Some(notice) = state
                            .notifications
                            .iter_mut()
                            .find(|notice| notice.id == notification_id)
                        {
                            notice.message = format!(
                                "{}: Open this draft and copy its text before discarding it.",
                                title.as_deref().unwrap_or("Draft")
                            );
                        }
                        return Task::none();
                    }
                    if let Some((document, _)) = key
                        .as_deref()
                        .and_then(|key| key.strip_prefix("draft-transfer:"))
                        .and_then(|rest| rest.split_once(':'))
                        && let Some(workspace) = state.workspace.as_mut()
                        && let Some(content) = workspace.editor().scratch(document)
                    {
                        let current_key = draft_transfer_key(document, &content.text());
                        if key.as_deref() != Some(current_key.as_str()) {
                            dismiss_workspace_notification(
                                &mut state.notifications,
                                notification_id,
                            );
                            append_workspace_notification(
                                &mut state.notifications,
                                WorkspaceNotification::action_required(
                                    current_key,
                                    format!(
                                        "{}: The draft changed. Copy its text before discarding it.",
                                        title.as_deref().unwrap_or("Draft")
                                    ),
                                ),
                            );
                            return Task::none();
                        }
                        workspace.editor_mut().finish_initial_prose(document);
                    }
                    dismiss_workspace_notification(&mut state.notifications, notification_id);
                    if state.notifications.is_empty() {
                        state.notification_drawer_open = false;
                    }
                }
                Task::none()
            }
            Message::CloseRequested(id) => self.close_window(id),
            Message::CloseProjectChooser => {
                if !self.opening_project {
                    self.project_chooser = None;
                    self.creating_project = false;
                    self.status = None;
                }
                Task::none()
            }
            Message::RecentProjectsRefreshed(result) => {
                match result {
                    Ok(Some(projects)) => self
                        .launcher
                        .set_recent_projects(launcher_recent_projects(projects)),
                    Ok(None) => {}
                    Err(error) => self.status = Some(DesktopStatus::Error(error)),
                }
                Task::none()
            }
            Message::ShowNewProject => {
                self.creating_project = true;
                iced::widget::operation::focus(iced::widget::Id::new("new-project-title"))
            }
            Message::CancelNewProject => {
                self.creating_project = false;
                self.status = None;
                Task::none()
            }
            Message::NewProjectTitleChanged(title) => {
                self.launcher.new_project_mut().set_title(title);
                Task::none()
            }
            Message::NewProjectDestinationChanged(destination) => {
                self.launcher.new_project_mut().set_destination(destination);
                Task::none()
            }
            Message::ChooseOpenProject => {
                let capability = self
                    .project_chooser
                    .and_then(|id| self.capability_for_window(id))
                    .unwrap_or(LAUNCHER_CAPABILITY);
                self.choose_directory(false, capability)
            }
            Message::ChooseNewProjectDestination => self.choose_directory(
                true,
                self.project_chooser
                    .and_then(|id| self.capability_for_window(id))
                    .unwrap_or(LAUNCHER_CAPABILITY),
            ),
            Message::DirectoryChosen { create, result } => {
                self.finish_directory_choice(create, result)
            }
            Message::LinkActionFinished { window, result } => {
                if self.windows.contains_key(&window)
                    && let Err(error) = result
                {
                    self.status = Some(DesktopStatus::Error(error));
                }
                Task::none()
            }
            Message::OpenRecentProject(project) => self.route_recent_project_open(project),
            Message::Shortcut { window, command } => self.activate_shortcut(window, command),
            Message::ShortcutCaptured { window, binding } => {
                if self.keybindings_busy {
                    return Task::none();
                }
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let settings = workspace.shortcut_settings_mut();
                let Some(command) = settings.shortcut_recording.clone() else {
                    return Task::none();
                };
                let Some(binding) = binding else {
                    settings.shortcut_recording = None;
                    settings.shortcut_error = None;
                    return Task::none();
                };
                let mut bindings = self.keybindings.clone();
                bindings.insert(command, Some(binding));
                self.save_keybindings(window, bindings)
            }
            Message::KeybindingsFinished { bindings, result } => {
                self.keybindings_busy = false;
                if result.is_ok() {
                    self.keybindings = bindings;
                }
                for window in self.windows.values_mut() {
                    if let NativeWindow::Project(state) = window
                        && let Some(workspace) = state.workspace.as_mut()
                    {
                        let settings = workspace.shortcut_settings_mut();
                        settings.shortcuts_busy = false;
                        settings.keybindings = self.keybindings.clone();
                        settings.shortcut_error = result.as_ref().err().cloned();
                        if result.is_ok() {
                            settings.shortcut_recording = None;
                        }
                    }
                }
                Task::none()
            }
            Message::PreferencesChanged(values) => {
                self.keybindings = values.keybindings.clone();
                self.assistant_preferences = self.callbacks.assistant_preferences();
                self.apply_ui_zoom(values.ui_zoom_percent);
                crate::motion::set_reduced(values.reduced_motion);
                self.launcher
                    .set_recent_projects(launcher_recent_projects(values.recent_projects));
                Task::none()
            }
            Message::AssistantModelsFinished {
                window,
                session,
                generation,
                profile,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session {
                    return Task::none();
                }
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.assistant_settings_mut().finish_model_catalog(
                        generation,
                        &profile,
                        result,
                        Instant::now(),
                    );
                }
                Task::none()
            }
            Message::AssistantModelSelected {
                window,
                session,
                expected,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session {
                    return Task::none();
                }
                if let Some(workspace) = state.workspace.as_mut() {
                    let settings = workspace.assistant_settings_mut();
                    settings.busy = false;
                    match result {
                        Ok(profile)
                            if self.assistant_preferences == expected
                                || self.assistant_preferences == profile =>
                        {
                            if settings.models_profile.as_ref() == Some(&expected) {
                                settings.models_profile = Some(profile.clone());
                                if let Some(index) = settings
                                    .models
                                    .iter()
                                    .position(|model| model == &profile.model)
                                {
                                    let selected = settings.models.remove(index);
                                    settings.models.insert(0, selected);
                                }
                            }
                            settings.saved_profile = profile.clone();
                            if !settings.dirty {
                                settings.profile = profile.clone();
                            }
                            settings.models_error = None;
                            self.assistant_preferences = profile;
                        }
                        Ok(_) => {
                            settings.models_error =
                                Some("Provider settings changed. Reopen the model picker.".into())
                        }
                        Err(error) => settings.models_error = Some(error),
                    }
                }
                Task::none()
            }
            Message::AssistantPlanFinished {
                retry,
                expected,
                window,
                session,
                edit_generation,
                cancelled,
                profile,
                result,
            } => {
                let result = *result;
                let current = matches!(self.windows.get(&window), Some(NativeWindow::Project(state)) if state.project.session == session && state.workspace.as_ref().is_some_and(|workspace| workspace.assistant_settings().plan_cancel.as_ref().is_some_and(|token| Arc::ptr_eq(token, &cancelled))));
                let owner_exists = matches!(self.windows.get(&window), Some(NativeWindow::Project(state)) if state.project.session == session);
                // A superseded attempt cannot update its replacement. A closed
                // origin may still complete a process-wide disconnect.
                if !current && owner_exists {
                    return Task::none();
                }
                let Some(profile) = profile else {
                    if current
                        && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                        && let Some(workspace) = state.workspace.as_mut()
                    {
                        let settings = workspace.assistant_settings_mut();
                        settings.plan_cancel = None;
                        settings.busy = false;
                        settings.error = result.err();
                    }
                    return Task::none();
                };
                if self.assistant_preferences != expected && self.assistant_preferences != profile {
                    if current
                        && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                        && let Some(workspace) = state.workspace.as_mut()
                    {
                        let settings = workspace.assistant_settings_mut();
                        settings.plan_cancel = None;
                        settings.busy = false;
                        settings.error = Some("AI settings changed while signing in. Reopen Settings to check the active account.".into());
                    }
                    return Task::none();
                }
                self.assistant_preferences = profile.clone();
                for (id, window_state) in &mut self.windows {
                    if let NativeWindow::Project(state) = window_state
                        && let Some(workspace) = state.workspace.as_mut()
                    {
                        if retry && result.is_ok() {
                            workspace.clear_plan_pause_errors();
                        }
                        let settings = workspace.assistant_settings_mut();
                        settings.saved_profile = profile.clone();
                        settings.plan_requests_blocked = profile.authentication
                            == parchmint_preferences::AssistantAuthentication::ChatGptPlan
                            && profile.chatgpt_credential_reference.is_none();
                        settings.models.clear();
                        settings.models_profile = None;
                        if current && *id == window {
                            settings.plan_cancel = None;
                            settings.busy = false;
                            settings.plan_welcome = !retry
                                && result.is_ok()
                                && profile.chatgpt_credential_reference.is_some()
                                && !cancelled.load(std::sync::atomic::Ordering::Acquire);
                            if settings.edit_generation == edit_generation
                                && !cancelled.load(std::sync::atomic::Ordering::Acquire)
                            {
                                settings.profile = profile.clone();
                                settings.dirty = false;
                                settings.key = Default::default();
                            }
                            settings.error = result.as_ref().err().cloned();
                        } else if !settings.dirty {
                            settings.profile = profile.clone();
                        }
                    }
                }
                Task::none()
            }
            Message::AssistantSettingsFinished {
                window,
                session,
                edit_generation,
                removing_key,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session {
                    return Task::none();
                }
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let settings = workspace.assistant_settings_mut();
                settings.busy = false;
                match result {
                    Ok(profile) => {
                        settings.saved_profile = profile.clone();
                        settings.plan_requests_blocked = profile.authentication
                            == parchmint_preferences::AssistantAuthentication::ChatGptPlan
                            && profile.chatgpt_credential_reference.is_none();
                        if !removing_key && settings.edit_generation == edit_generation {
                            settings.profile = profile.clone();
                            settings.key = Default::default();
                            settings.dirty = false;
                        }
                        settings.error = None;
                        self.assistant_preferences = profile;
                    }
                    Err(error) => settings.error = Some(error),
                }
                Task::none()
            }
            Message::AssistantFinished {
                window,
                capability,
                session,
                tab,
                conversation_id,
                request_id,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.window != capability || state.project.session != session {
                    return Task::none();
                }
                Self::sync_live_editor_revisions(state);
                let pending = {
                    let Some(workspace) = state.workspace.as_mut() else {
                        return Task::none();
                    };
                    let Some(thread) = workspace.assistant_thread_by_id_mut(tab, &conversation_id)
                    else {
                        return Task::none();
                    };
                    if !thread
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.id == request_id)
                    {
                        return Task::none();
                    }
                    thread.progress = Default::default();
                    thread.pending.take().expect("matching request is pending")
                };
                if let Some(origin) = pending.edit_origin {
                    let current = state.workspace.as_ref().is_some_and(|workspace| {
                        workspace.check_edit_is_current(&conversation_id, &origin)
                    });
                    let warning = result
                        .as_ref()
                        .ok()
                        .and_then(|result| result.usage_warning.clone());
                    let proposal = result.and_then(|mut result| {
                        let target = result
                            .edit_proposal_target
                            .take()
                            .ok_or_else(|| "The proposed edit was invalid.".to_owned())?;
                        let source = origin
                            .finding_snapshot
                            .evidence
                            .get(origin.evidence)
                            .ok_or_else(|| "The proposed edit was invalid.".to_owned())?;
                        let expected_id = stable_id_bytes(&source.document_id)
                            .map_err(|_| "The proposed edit was invalid.".to_owned())?;
                        if !current
                            || target.document.as_bytes() != &expected_id
                            || target.revision != source.document_revision
                            || target.original != source.text
                            || source.anchor.as_deref()
                                != Some(format!("text:{}:{}", target.start, target.end).as_str())
                            || !result.response.tool_calls.is_empty()
                        {
                            return Err(
                                "The source or project context changed. Run the check again."
                                    .to_owned(),
                            );
                        }
                        parchmint_assistant_core::edit_proposal::validate_replacement(
                            &result.response.text,
                            &target.original,
                        )
                        .map_err(|_| "The proposed edit was invalid.".to_owned())?;
                        Ok(crate::project_workspace::AssistantEditProposal {
                            origin,
                            target,
                            replacement: result.response.text,
                            usage_warning: result.usage_warning,
                        })
                    });
                    if let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                        workspace.assistant_thread_by_id_mut(tab, &conversation_id)
                    }) {
                        match proposal {
                            Ok(proposal) => {
                                thread.edit_proposal = Some(proposal);
                                thread.error = None;
                            }
                            Err(error) => {
                                thread.error = Some(match warning {
                                    Some(warning) => format!("{error} {warning}"),
                                    None => error,
                                })
                            }
                        }
                    }
                    return Task::none();
                }
                let mut proposal = None;
                let result = result.and_then(|mut result| {
                    if let Some(origin) = pending.note_origin.as_ref() {
                        let calls = &result.response.tool_calls;
                        let Some(call) = (calls.len() == 1).then(|| &calls[0]) else {
                            return Err(
                                "The assistant did not prepare a note. Your request is retained."
                                    .into(),
                            );
                        };
                        let Some(arguments) = call.arguments.as_object() else {
                            return Err("The proposed note was invalid.".into());
                        };
                        let Some(body) = (call.name == "create_note" && arguments.len() == 1)
                            .then(|| arguments.get("body").and_then(|value| value.as_str()))
                            .flatten()
                            .map(str::trim)
                            .filter(|body| !body.is_empty() && body.chars().count() <= 4096)
                        else {
                            return Err("The proposed note was invalid.".into());
                        };
                        proposal = Some(body.to_owned());
                        Self::create_assistant_note(state, origin, body)?;
                        proposal = None;
                        result.response.text = "Note added.".to_owned();
                        result.response.tool_calls.clear();
                    } else if result.response.tool_calls.iter().any(|call| {
                        if call.name == "edit_research_document" {
                            return pending.mode != crate::AssistantDockTab::Research
                                || result.edit_proposal_target.as_ref().is_none_or(|target| {
                                    let Some(arguments) = call.arguments.as_object() else { return true; };
                                    let Some(source) = arguments.get("source_id").and_then(|value| value.as_str())
                                        .and_then(|id| result.context.iter().find(|source| source.source_id == id)) else { return true; };
                                    arguments.len() != 3
                                        || source.section != parchmint_assistant_api::ProjectSection::Research
                                        || source.original.is_some()
                                        || source.document_id != stable_id_string(target.document.as_bytes())
                                        || source.document_revision != target.revision
                                        || source.text != target.original
                                        || source.anchor.as_deref() != Some(format!("text:{}:{}", target.start, target.end).as_str())
                                        || arguments.get("original").and_then(|value| value.as_str()) != Some(target.original.as_str())
                                        || arguments.get("replacement").and_then(|value| value.as_str()).is_none_or(|replacement|
                                            parchmint_assistant_core::edit_proposal::validate_replacement(replacement, &target.original).is_err())
                                });
                        }
                        call.name != "open_document"
                            || call.arguments.as_object().is_none_or(|arguments| {
                                arguments.len() != 1
                                    || arguments.get("source_id").and_then(|value| value.as_str())
                                        .is_none_or(|source| !result.context.iter().any(|passage| passage.source_id == source))
                            })
                    }) {
                        return Err("The assistant requested an unauthorized action.".into());
                    }
                    Ok(result)
                });
                if let Ok(answer) = &result {
                    let context_title = answer
                        .context
                        .iter()
                        .find(|source| {
                            source.section != parchmint_assistant_api::ProjectSection::Notes
                        })
                        .map(|source| source.title.as_str());
                    state
                        .workspace
                        .as_mut()
                        .expect("workspace remains open")
                        .update_assistant_auto_title(
                            &conversation_id,
                            &pending.prompt,
                            &answer.response.text,
                            context_title,
                        );
                }
                let Some(thread) = state
                    .workspace
                    .as_mut()
                    .expect("workspace remains open")
                    .assistant_thread_by_id_mut(tab, &conversation_id)
                else {
                    return Task::none();
                };
                thread.note_proposal = proposal;
                match result {
                    Ok(result) => {
                        thread.forget_interrupted(&pending.prompt, pending.mode);
                        thread.append_turn(crate::project_workspace::AssistantTurn {
                            mode: pending.mode,
                            question: pending.prompt,
                            result,
                        });
                        thread.error = None;
                    }
                    Err(error) => {
                        thread.remember_interrupted(pending.prompt, pending.mode);
                        thread.error = Some(error);
                    }
                }
                let error = Self::queue_assistant_conversation(state).err();
                if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                    workspace.set_assistant_history_error(Some(error));
                }
                Task::none()
            }
            Message::ZoomFinished { value, result } => {
                match result {
                    Ok(()) => {
                        self.apply_ui_zoom(value);
                        self.status = None;
                    }
                    Err(error) => self.status = Some(DesktopStatus::Error(error)),
                }
                Task::none()
            }
            Message::MotionFinished { value, result } => {
                match result {
                    Ok(()) => {
                        crate::motion::set_reduced(value);
                        self.status = None;
                    }
                    Err(error) => self.status = Some(DesktopStatus::Error(error)),
                }
                Task::none()
            }
            Message::CreateProject => self.route_project_create(),
            Message::ProjectOpenFinished { project, result } => {
                self.opening_project = false;
                self.finish_project_open(project, result)
            }
            Message::ProjectSurface { window, message } => {
                self.update_project_surface(window, message)
            }
            Message::EditorProjectionPersisted {
                window,
                session,
                ticket,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session {
                    return Task::none();
                }
                let run = match result {
                    Ok(run) => run,
                    Err(error) => ProjectionRun {
                        projected: BTreeMap::new(),
                        result: Err(error.for_current_session_save()),
                    },
                };
                state.autosave.record_projected(run.projected);
                state.autosave.save_in_flight = false;
                let close_after_save = state.autosave.close_after_save;
                state.autosave.close_after_save = false;
                let persist = if run.result.is_ok() {
                    Self::workspace_persist_task(window, state)
                } else {
                    Task::none()
                };
                match run.result {
                    Ok(completion) => {
                        state.autosave.finish_save(&ticket);
                        Self::accept_persistence_snapshot(state, completion.snapshot);
                        Self::prune_durable_unmounted_sessions(state);
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace
                                .update(ProjectMessage::SaveCompleted(completion.saved_revision));
                        }
                        self.status = None;
                        if close_after_save
                            && !state.project_mutations.blocks_close()
                            && !state.opaque_mutations.blocks_close()
                        {
                            return persist.chain(self.continue_close_window(window));
                        } else if close_after_save {
                            state.autosave.close_after_save = true;
                        } else if state.autosave.explicit_save_waiting
                            && !state.project_mutations.blocks_close()
                            && !state.opaque_mutations.blocks_close()
                        {
                            return persist.chain(
                                self.start_projection_save(window, ProjectSaveKind::Explicit),
                            );
                        } else if let Some(export) = state.pending_export.take() {
                            return persist.chain(Self::export_task(
                                window,
                                export.ticket,
                                export.ports,
                                export.selection,
                                export.options,
                            ));
                        } else if let Some(request) = state.pending_global_search.take()
                            && let Some(workspace) = state.workspace.as_mut()
                        {
                            return persist.chain(Self::start_global_search(
                                window,
                                workspace,
                                state.service_feeds.as_ref(),
                                request,
                            ));
                        }
                    }
                    Err(outcome) => {
                        state.autosave.failed();
                        let outcome = outcome.for_current_session_save();
                        let unavailable = matches!(outcome, NativeTaskOutcome::Unavailable);
                        let Some(error) = outcome.save_failure_message() else {
                            if close_after_save {
                                self.closing_windows.remove(&window);
                            }
                            return Task::none();
                        };
                        self.status = Some(DesktopStatus::Error(error.clone()));
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace.update(ProjectMessage::SaveFailed(error.clone()));
                            Self::fail_pending_global_search(
                                workspace,
                                &mut state.pending_global_search,
                                format!("Project search could not save the latest draft: {error}"),
                            );
                            Self::fail_pending_export(
                                workspace,
                                &mut state.pending_export,
                                format!("Export could not save the latest draft: {error}"),
                            );
                        }
                        if close_after_save {
                            if let Some(workspace) = state.workspace.as_mut() {
                                workspace.update(ProjectMessage::DismissModal);
                            }
                            self.status = None;
                            self.closing_windows.remove(&window);
                            self.close_failures.insert(state.project.window, error);
                        } else if !unavailable
                            && state.autosave.explicit_save_waiting
                            && !state.project_mutations.blocks_close()
                            && !state.opaque_mutations.blocks_close()
                        {
                            return persist.chain(
                                self.start_projection_save(window, ProjectSaveKind::Explicit),
                            );
                        }
                    }
                }
                Task::batch([
                    persist,
                    Self::launch_next_persistent_mutation(window, state),
                ])
            }
            Message::RecoveryProjectionPersisted {
                window,
                session,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session {
                    return Task::none();
                }
                state.autosave.recovery_projection_in_flight = false;
                let failure = match result {
                    Ok(run) => {
                        state.autosave.record_projected(run.projected);
                        run.result
                            .err()
                            .and_then(NativeTaskOutcome::save_failure_message)
                    }
                    Err(outcome) => outcome.save_failure_message(),
                };
                if let Some(error) = failure {
                    state.autosave.failed();
                    if let Some(workspace) = state.workspace.as_mut() {
                        Self::fail_pending_global_search(
                            workspace,
                            &mut state.pending_global_search,
                            format!("Project search could not record the latest draft: {error}"),
                        );
                        Self::fail_pending_export(
                            workspace,
                            &mut state.pending_export,
                            format!("Export could not record the latest draft: {error}"),
                        );
                    }
                    if state.autosave.close_after_save {
                        state.autosave.close_after_save = false;
                        self.closing_windows.remove(&window);
                        self.close_failures
                            .insert(state.project.window, error.clone());
                    }
                    self.status = Some(DesktopStatus::Error(error));
                    return Self::launch_next_persistent_mutation(window, state);
                }
                let explicit_save = state.autosave.explicit_save_waiting;
                let flush_pending_draft = explicit_save
                    || state.pending_global_search.is_some()
                    || state.pending_export.is_some();
                let mutations_are_idle = !state.project_mutations.blocks_close()
                    && !state.opaque_mutations.blocks_close();
                if state.autosave.close_after_save && mutations_are_idle {
                    state.autosave.close_after_save = false;
                    return self.continue_close_window(window);
                }
                if flush_pending_draft && mutations_are_idle {
                    let kind = if explicit_save {
                        ProjectSaveKind::Explicit
                    } else {
                        ProjectSaveKind::Autosave
                    };
                    return self.start_projection_save(window, kind);
                }
                Self::launch_next_persistent_mutation(window, state)
            }
            Message::ClipboardWriteFinished {
                window,
                request,
                result,
            } => self.finish_clipboard_write(window, request, result),
            Message::ClipboardReadFinished {
                window,
                request,
                result,
            } => self.finish_clipboard_read(window, request, result),
            Message::AutosaveTick(now) => self.autosave_tick(now),
            Message::ResearchOriginalSaved {
                window,
                capability,
                session,
                result,
            } => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                    && state.project.window == capability
                    && state.project.session == session
                {
                    match result {
                        Ok(true) => append_workspace_notification(
                            &mut state.notifications,
                            WorkspaceNotification::information("Original source saved"),
                        ),
                        Ok(false) => {}
                        Err(error) => {
                            if let Some(workspace) = state.workspace.as_mut() {
                                workspace.report_error("Research", error);
                            }
                        }
                    }
                }
                Task::none()
            }
            Message::AssistantProgressTick => Task::none(),
            Message::AssistantHistoryTick => {
                for native in self.windows.values_mut() {
                    let NativeWindow::Project(state) = native else {
                        continue;
                    };
                    if !state
                        .workspace
                        .as_ref()
                        .is_some_and(|workspace| workspace.assistant_history_check_pending())
                    {
                        continue;
                    }
                    let status = state
                        .project
                        .ports()
                        .map(|ports| {
                            let access = ports.access().map_err(|error| error.to_string())?;
                            access
                                .assistant(|assistant| {
                                    assistant.map(|service| service.conversation_write_pending())
                                })
                                .map_err(|error| error.to_string())?
                                .transpose()
                                .map(|pending| pending.unwrap_or(false))
                        })
                        .unwrap_or(Ok(false));
                    state
                        .workspace
                        .as_mut()
                        .expect("pending workspace exists")
                        .accept_assistant_history_status(status);
                }
                Task::none()
            }
            #[cfg(any(test, target_os = "linux"))]
            Message::SystemAppearanceObserved(appearance) => {
                self.system_appearance_event(appearance)
            }
            #[cfg(not(target_os = "linux"))]
            Message::SystemThemeMode(mode) => match mode {
                iced::theme::Mode::Light => self.system_appearance_event(SystemAppearance::Light),
                iced::theme::Mode::Dark => self.system_appearance_event(SystemAppearance::Dark),
                iced::theme::Mode::None => Task::none(),
            },
            Message::SystemAppearanceChangedFinished { generation, result } => {
                if self.appearance_mode != AppearanceMode::System
                    || generation != self.last_appearance_generation
                {
                    return Task::none();
                }
                match result {
                    Ok(Some(appearance)) => {
                        self.apply_appearance(appearance);
                        self.status = None;
                    }
                    Ok(None) => {}
                    Err(error) => self.status = Some(DesktopStatus::Error(error)),
                }
                Task::none()
            }
            #[cfg(target_os = "linux")]
            Message::SystemAppearanceStreamFailed(error) => {
                self.status = Some(DesktopStatus::Error(error));
                Task::none()
            }
            Message::SaveFinished {
                window,
                session,
                purpose,
                result,
            } => {
                let mut persist = Task::none();
                let mut terminal = None;
                let mut terminal_error = None;
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    if state.project.session != session {
                        return Task::none();
                    }
                    state.autosave.save_in_flight = false;
                    match result {
                        Ok(revision) => {
                            if matches!(purpose, SavePurpose::Untracked) {
                                persist = Self::workspace_persist_task(window, state);
                            }
                            if let Some(workspace) = state.workspace.as_mut() {
                                workspace.update(ProjectMessage::SaveCompleted(revision));
                            }
                            self.status = None;
                            terminal = match purpose {
                                SavePurpose::ProjectMutation(ticket) => {
                                    Some(PersistentMutationTerminal::ProjectSucceeded(ticket))
                                }
                                SavePurpose::OpaqueMutation(token) => {
                                    Some(PersistentMutationTerminal::OpaqueSucceeded(token))
                                }
                                SavePurpose::Untracked => None,
                            };
                        }
                        Err(outcome) => {
                            terminal = match purpose {
                                SavePurpose::ProjectMutation(ticket) => {
                                    Some(PersistentMutationTerminal::ProjectSaveFailed(ticket))
                                }
                                SavePurpose::OpaqueMutation(token) => {
                                    Some(PersistentMutationTerminal::OpaqueSaveFailed(token))
                                }
                                SavePurpose::Untracked => None,
                            };
                            let error = outcome
                                .for_current_session_save()
                                .save_failure_message()
                                .expect("current-session save failures are retryable");
                            if let Some(workspace) = state.workspace.as_mut() {
                                workspace.update(ProjectMessage::SaveFailed(error.clone()));
                            }
                            self.status = Some(DesktopStatus::Error(error.clone()));
                            terminal_error = Some(error);
                        }
                    }
                }
                let next = if let Some(terminal) = terminal {
                    self.after_persistent_mutation_terminal(window, terminal, terminal_error)
                } else if terminal_error.is_some() {
                    Task::none()
                } else if self
                    .windows
                    .get(&window)
                    .is_some_and(|native| match native {
                        NativeWindow::Project(state) => state.autosave.close_after_save,
                        NativeWindow::Launcher => false,
                    })
                {
                    self.continue_close_window(window)
                } else {
                    match self.windows.get_mut(&window) {
                        Some(NativeWindow::Project(state)) => {
                            Self::launch_next_persistent_mutation(window, state)
                        }
                        _ => Task::none(),
                    }
                };
                Task::batch([persist, next])
            }
            Message::ProjectEffectFinished {
                window,
                mutation,
                opening_document,
                result,
            } => {
                if let Some((document, attempt)) = &opening_document
                    && let Some(NativeWindow::Project(state)) = self.windows.get(&window)
                    && let Some(workspace) = state.workspace.as_ref()
                    && (workspace.editor().draft_transfer_attempt(document) != Some(*attempt)
                        || !workspace.editor().initial_prose_pending(document))
                {
                    return Task::none();
                }
                if result.is_err()
                    && let Some((document, attempt)) = opening_document.as_ref()
                    && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                {
                    fail_draft_transfer(state, document, *attempt, true);
                    self.closing_windows.remove(&window);
                }
                self.finish_project_effect(window, mutation, None, result)
            }
            Message::HistoryWorkflowFinished {
                window,
                session,
                mutation,
                saved,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session
                    || state.project_mutations.active.as_ref() != Some(&mutation)
                {
                    return Task::none();
                }
                state.autosave.save_in_flight = false;
                let result = match result {
                    Ok(run) => {
                        state.autosave.record_projected(run.projected);
                        run.result
                    }
                    Err(message) => Err(ProjectRuntimeError::Port {
                        service: if matches!(
                            mutation.effect,
                            ProjectEffect::SetContinuityDecision { .. }
                        ) {
                            "Continuity decision"
                        } else {
                            "History workflow"
                        },
                        message,
                    }),
                };
                if result.is_ok() {
                    state.autosave.finish_save(&saved);
                }
                let task = self.finish_project_effect(window, Some(mutation), None, result);
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                    && !state.autosave.dirty_sessions.is_empty()
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.update(ProjectMessage::MarkEditorDirty);
                }
                task
            }
            Message::EditorEffectFinished {
                window,
                mutation,
                target,
                draft_mount,
                result,
            } => {
                if let Some((document, attempt)) = &draft_mount
                    && let Some(NativeWindow::Project(state)) = self.windows.get(&window)
                    && let Some(workspace) = state.workspace.as_ref()
                    && (workspace.editor().draft_transfer_attempt(document) != Some(*attempt)
                        || !workspace.editor().initial_prose_pending(document))
                {
                    return Task::none();
                }
                if let Some((pane, generation)) = target {
                    let current = self.windows.get(&window).and_then(|native| match native {
                        NativeWindow::Project(state) => state.workspace.as_ref(),
                        NativeWindow::Launcher => None,
                    });
                    if current.is_none_or(|workspace| {
                        workspace.editor().pane(pane).mount_generation() != generation
                    }) {
                        return Task::none();
                    }
                }
                if result.is_err()
                    && let Some((document, attempt)) = draft_mount.as_ref()
                    && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                {
                    fail_draft_transfer(state, document, *attempt, true);
                    self.closing_windows.remove(&window);
                }
                self.finish_editor_effect(window, mutation, draft_mount, result)
            }
            Message::SpellcheckFinished {
                window,
                ticket,
                result,
            } => self.finish_spellcheck(window, ticket, result),
            Message::SearchFinished {
                window,
                ticket,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                match result {
                    Ok(batches) => {
                        for batch in batches {
                            let accepted = state
                                .service_feeds
                                .as_ref()
                                .is_some_and(|feeds| feeds.search().accept_batch(&batch).is_ok());
                            if accepted {
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket.clone(),
                                    batch.reducer_payload(),
                                ));
                            }
                        }
                    }
                    Err(outcome) => {
                        let Some(error) = outcome.failure_message() else {
                            return Task::none();
                        };
                        workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                            ticket,
                            ProjectTaskPayload::Failed(error.clone()),
                        ));
                        self.status = Some(DesktopStatus::Error(error));
                    }
                }
                Task::none()
            }
            Message::HistoryFinished {
                window,
                ticket,
                append,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let (payload, next_cursor) = match result {
                    Ok(mut history) => {
                        let next_cursor = history
                            .next_cursor
                            .as_ref()
                            .map(|cursor| cursor.as_str().to_owned());
                        if append {
                            let mut checkpoints = workspace.history().checkpoints().to_vec();
                            checkpoints.append(&mut history.checkpoints);
                            history.checkpoints = checkpoints;
                        }
                        (history.reducer_payload(), next_cursor)
                    }
                    Err(outcome) => {
                        let Some(error) = outcome.failure_message() else {
                            return Task::none();
                        };
                        (ProjectTaskPayload::Failed(error), None)
                    }
                };
                if workspace.accept_completion(ProjectTaskCompletion::for_ticket(ticket, payload)) {
                    workspace.finish_history_page(next_cursor);
                    if !append
                        && workspace.history().error().is_none()
                        && let Some(checkpoint) = workspace
                            .history()
                            .selected_checkpoint_id()
                            .map(str::to_owned)
                    {
                        // Returning from authoring must compare the new live
                        // draft, even when the selected checkpoint is unchanged.
                        return self.update_project_surface(
                            window,
                            ProjectSurfaceMessage::Project(
                                ProjectMessage::SelectHistoryCheckpoint(checkpoint),
                            ),
                        );
                    }
                }
                Task::none()
            }
            Message::HistoryPreviewFinished {
                window,
                ticket,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let payload = match result {
                    Ok(preview) => preview.into_reducer_payload(),
                    Err(outcome) => {
                        let Some(error) = outcome.failure_message() else {
                            return Task::none();
                        };
                        ProjectTaskPayload::Failed(error)
                    }
                };
                workspace.accept_completion(ProjectTaskCompletion::for_ticket(ticket, payload));
                Task::none()
            }
            Message::HistoryMaintenanceFinished { window, result } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                match result {
                    Ok(status) => {
                        workspace.update(ProjectMessage::HistoryMaintenanceLoaded(status));
                    }
                    Err(error) => workspace.fail_history_workflow(error),
                }
                Task::none()
            }
            Message::HistoryReinitialized {
                window,
                mutation,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let terminal_error = result.as_ref().err().cloned();
                match result {
                    Ok(message) => {
                        workspace.update(ProjectMessage::HistoryReinitialized(message));
                    }
                    Err(error) => workspace.fail_history_workflow(error),
                }
                if let Some(token) = mutation {
                    let terminal = if terminal_error.is_some() {
                        PersistentMutationTerminal::OpaqueFailed(token)
                    } else {
                        PersistentMutationTerminal::OpaqueSucceeded(token)
                    };
                    return self.after_persistent_mutation_terminal(
                        window,
                        terminal,
                        terminal_error,
                    );
                }
                Task::none()
            }
            Message::ExportDestinationChosen { window, result } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                match result {
                    Ok(selection) => {
                        let display = selection
                            .as_ref()
                            .map(|selection| selection.as_path().display().to_string());
                        if selection.is_some() {
                            state.export_destination = selection;
                        }
                        workspace.update(ProjectMessage::SetExportDestination(display));
                    }
                    Err(error) => {
                        workspace.update(ProjectMessage::ExportFailed(error));
                    }
                };
                Task::none()
            }
            Message::DeletedPreviewFinished {
                window,
                ticket,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let payload = match result {
                    Ok(preview) => preview.reducer_payload(),
                    Err(outcome) => {
                        let Some(error) = outcome.failure_message() else {
                            return Task::none();
                        };
                        ProjectTaskPayload::Failed(error)
                    }
                };
                workspace.accept_completion(ProjectTaskCompletion::for_ticket(ticket, payload));
                Task::none()
            }
            Message::ReplacementPreviewFinished {
                window,
                ticket,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let payload = result
                    .map(|()| ProjectTaskPayload::ReplacementPreviewReady)
                    .unwrap_or_else(ProjectTaskPayload::Failed);
                workspace.accept_completion(ProjectTaskCompletion::for_ticket(ticket, payload));
                Task::none()
            }
            Message::ReplacementApplyFinished {
                window,
                ticket,
                mutation,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                match *result {
                    Ok(snapshot) => {
                        let revision = snapshot.project.revision.value();
                        let snapshot = Arc::new(snapshot);
                        let replaced_documents = state
                            .project
                            .project_ui
                            .as_ref()
                            .map(|project_ui| {
                                snapshot
                                    .documents
                                    .iter()
                                    .filter(|replacement| {
                                        project_ui
                                            .snapshot
                                            .documents
                                            .iter()
                                            .find(|current| {
                                                current.document_id == replacement.document_id
                                            })
                                            .is_none_or(|current| {
                                                current.body != replacement.body
                                                    || current.comments != replacement.comments
                                            })
                                    })
                                    .map(|document| document.document_id)
                                    .collect::<BTreeSet<_>>()
                            })
                            .unwrap_or_default();
                        if let Some(project_ui) = state.project.project_ui.as_mut() {
                            project_ui.snapshot = Arc::clone(&snapshot);
                            state.effect_executor = Some(NativeProjectEffectExecutor::new(
                                project_ui.ports.clone(),
                                Arc::clone(&snapshot),
                            ));
                        }
                        if let Err(error) = Self::remount_replaced_documents(
                            state,
                            snapshot.as_ref(),
                            &replaced_documents,
                            self.appearance,
                        ) {
                            self.status = Some(DesktopStatus::Error(format!(
                                "Could not refresh replaced document in the editor: {error}"
                            )));
                        }
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                ticket,
                                ProjectTaskPayload::ReplacementApplied { revision },
                            ));
                        }
                        let Some(ports) = state.project.ports().cloned() else {
                            return self.after_persistent_mutation_terminal(
                                window,
                                PersistentMutationTerminal::OpaqueFailed(mutation),
                                Some(
                                    "Project replacement completed without a persistence port."
                                        .to_owned(),
                                ),
                            );
                        };
                        state.autosave.save_in_flight = true;
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace.update(ProjectMessage::StartSave(revision));
                        }
                        Self::save_task(
                            window,
                            ports,
                            ProjectSaveKind::Structural,
                            SavePurpose::OpaqueMutation(mutation),
                        )
                    }
                    Err(error) => {
                        let accepted = state.workspace.as_mut().is_some_and(|workspace| {
                            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                ticket,
                                ProjectTaskPayload::Failed(error.clone()),
                            ))
                        });
                        if accepted {
                            self.status = Some(DesktopStatus::Error(error.clone()));
                        }
                        self.after_persistent_mutation_terminal(
                            window,
                            PersistentMutationTerminal::OpaqueFailed(mutation),
                            Some(error),
                        )
                    }
                }
            }
            Message::ExportOperationStarted {
                window,
                ticket,
                operation,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let accepted = state.workspace.as_mut().is_some_and(|workspace| {
                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                        ticket,
                        ProjectTaskPayload::ExportPlanning,
                    ))
                });
                if accepted {
                    state.active_export = Some(operation);
                }
                Task::none()
            }
            Message::ExportProgressed {
                window,
                ticket,
                operation,
                progress,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.active_export != Some(operation) {
                    return Task::none();
                }
                let payload = match progress {
                    ExportProgress::Planning => ProjectTaskPayload::ExportPlanning,
                    ExportProgress::Rendering { completed, total } => {
                        ProjectTaskPayload::ExportProgress { completed, total }
                    }
                    ExportProgress::Committing => ProjectTaskPayload::ExportCommitting,
                };
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(ticket, payload));
                }
                Task::none()
            }
            Message::ExportFinished {
                window,
                ticket,
                operation,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if operation.is_some() && state.active_export != operation {
                    return Task::none();
                }
                let Some(workspace) = state.workspace.as_mut() else {
                    return Task::none();
                };
                let payload = match result {
                    Ok(ExportOutcome::Completed(artifact)) => {
                        ProjectTaskPayload::ExportSucceeded { artifact }
                    }
                    Ok(ExportOutcome::Cancelled) => ProjectTaskPayload::ExportCancelled,
                    Err(outcome) => {
                        let Some(error) = outcome.failure_message() else {
                            return Task::none();
                        };
                        ProjectTaskPayload::Failed(error)
                    }
                };
                workspace.accept_completion(ProjectTaskCompletion::for_ticket(ticket, payload));
                if state.active_export == operation {
                    state.active_export = None;
                }
                Task::none()
            }
            Message::ExportCancelFinished {
                window,
                operation,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.active_export == Some(operation)
                    && let Err(error) = result
                {
                    self.status = Some(DesktopStatus::Error(error));
                }
                Task::none()
            }
            Message::ExportArtifactActionFinished(result) => {
                match result {
                    Ok(()) => self.status = None,
                    Err(error) => self.status = Some(DesktopStatus::Error(error)),
                }
                Task::none()
            }
            Message::RecoveryReconciled {
                window,
                session,
                ticket,
                result,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                if state.project.session != session {
                    return Task::none();
                }
                match result {
                    Ok(recovery) => {
                        let acceptance = recovery.acceptance;
                        let payload = if recovery.acceptance.is_some() {
                            ProjectTaskPayload::RecoveryAvailable {
                                accepted_records: recovery.accepted_records,
                                affected_documents: recovery
                                    .affected_documents
                                    .into_iter()
                                    .map(|summary| (summary.document_id, summary.revision))
                                    .collect(),
                                isolation: recovery.isolation,
                            }
                        } else if let Some(isolation) = recovery.isolation {
                            ProjectTaskPayload::Failed(format!(
                                "Recovery records were isolated and cannot be applied: {isolation}"
                            ))
                        } else {
                            ProjectTaskPayload::RecoveryUnavailable
                        };
                        let resolved = matches!(payload, ProjectTaskPayload::RecoveryUnavailable);
                        let accepted = state.workspace.as_mut().is_some_and(|workspace| {
                            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                ticket, payload,
                            ))
                        });
                        if accepted {
                            state.recovery_acceptance = acceptance;
                        }
                        if resolved && accepted {
                            self.status = None;
                            return self.activate_reconciled_project(window, None);
                        }
                        Task::none()
                    }
                    Err(NativeTaskOutcome::Unavailable) => {
                        let accepted = state.workspace.as_mut().is_some_and(|workspace| {
                            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                ticket,
                                ProjectTaskPayload::RecoveryUnavailable,
                            ))
                        });
                        if accepted {
                            self.status = None;
                            return self.activate_reconciled_project(window, None);
                        }
                        Task::none()
                    }
                    Err(outcome) => {
                        let Some(error) = outcome.failure_message() else {
                            return Task::none();
                        };
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                ticket,
                                ProjectTaskPayload::Failed(error.clone()),
                            ));
                        }
                        self.status = Some(DesktopStatus::Error(error));
                        Task::none()
                    }
                }
            }
            Message::RecoveryAccepted {
                window,
                session,
                ticket,
                mutation,
                result,
            } => {
                let mut recovered_document = None;
                let mut activate = false;
                let mut failed = None;
                let mut canceled = false;
                {
                    let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                        return Task::none();
                    };
                    if state.project.session != session {
                        return Task::none();
                    }
                    let Some(workspace) = state.workspace.as_mut() else {
                        return Task::none();
                    };
                    match result {
                        Ok(accepted) => {
                            let recovered_revision = accepted.project_revision;
                            let snapshot = Arc::new(accepted.snapshot);
                            let fully_resolved = accepted.isolation.is_none();
                            let payload = accepted.isolation.as_ref().map_or_else(
                                || ProjectTaskPayload::RecoveryAccepted {
                                    revision: recovered_revision,
                                },
                                |isolation| {
                                    ProjectTaskPayload::Failed(format!(
                                        "Recovered edits were saved, but isolated records remain: {isolation}"
                                    ))
                                },
                            );
                            let completion_accepted = workspace.accept_completion(
                                ProjectTaskCompletion::for_ticket(ticket, payload),
                            );
                            if completion_accepted {
                                recovered_document = accepted.recovered_document;
                                workspace.reconcile_snapshot(&snapshot);
                                if let Some(project_ui) = state.project.project_ui.as_mut() {
                                    project_ui.snapshot = Arc::clone(&snapshot);
                                    state.effect_executor = Some(NativeProjectEffectExecutor::new(
                                        project_ui.ports.clone(),
                                        Arc::clone(&snapshot),
                                    ));
                                }
                            }
                            activate = completion_accepted && fully_resolved;
                        }
                        Err(outcome) => {
                            if matches!(outcome, NativeTaskOutcome::StaleSession) {
                                canceled = true;
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::RecoveryCanceled,
                                ));
                            } else if let Some(error) = outcome.failure_message() {
                                failed = Some(error.clone());
                                let completion_accepted =
                                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                        ticket,
                                        ProjectTaskPayload::Failed(error.clone()),
                                    ));
                                if completion_accepted {
                                    self.status = Some(DesktopStatus::Error(error));
                                }
                            }
                        }
                    }
                }
                let continuation = if let Some(token) = mutation {
                    let terminal = if canceled {
                        PersistentMutationTerminal::OpaqueDiscarded(token)
                    } else if failed.is_some() {
                        PersistentMutationTerminal::OpaqueFailed(token)
                    } else {
                        PersistentMutationTerminal::OpaqueSucceeded(token)
                    };
                    self.after_persistent_mutation_terminal(window, terminal, failed)
                } else {
                    Task::none()
                };
                if activate {
                    self.status = None;
                    Task::batch([
                        continuation,
                        self.activate_reconciled_project(window, recovered_document),
                    ])
                } else {
                    continuation
                }
            }
            Message::RecoveryDiscarded {
                window,
                session,
                ticket,
                mutation,
                result,
            } => {
                let mut activate = false;
                let mut failed = None;
                let mut canceled = false;
                {
                    let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                        return Task::none();
                    };
                    if state.project.session != session {
                        return Task::none();
                    }
                    let Some(workspace) = state.workspace.as_mut() else {
                        return Task::none();
                    };
                    match result {
                        Ok(discarded) => {
                            let snapshot = Arc::new(discarded.snapshot);
                            let fully_resolved = discarded.isolation.is_none();
                            let payload = discarded.isolation.as_ref().map_or(
                                ProjectTaskPayload::RecoveryDiscarded {
                                    revision: discarded.project_revision,
                                },
                                |isolation| {
                                    ProjectTaskPayload::Failed(format!(
                                        "Current state was kept, but isolated records remain: {isolation}"
                                    ))
                                },
                            );
                            let completion_accepted = workspace.accept_completion(
                                ProjectTaskCompletion::for_ticket(ticket, payload),
                            );
                            if completion_accepted {
                                workspace.reconcile_snapshot(&snapshot);
                                if let Some(project_ui) = state.project.project_ui.as_mut() {
                                    project_ui.snapshot = Arc::clone(&snapshot);
                                    state.effect_executor = Some(NativeProjectEffectExecutor::new(
                                        project_ui.ports.clone(),
                                        Arc::clone(&snapshot),
                                    ));
                                }
                            }
                            activate = completion_accepted && fully_resolved;
                        }
                        Err(outcome) => {
                            if matches!(outcome, NativeTaskOutcome::StaleSession) {
                                canceled = true;
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::RecoveryCanceled,
                                ));
                            } else if let Some(error) = outcome.failure_message() {
                                failed = Some(error.clone());
                                let completion_accepted =
                                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                        ticket,
                                        ProjectTaskPayload::Failed(error.clone()),
                                    ));
                                if completion_accepted {
                                    self.status = Some(DesktopStatus::Error(error));
                                }
                            }
                        }
                    }
                }
                let continuation = if let Some(token) = mutation {
                    let terminal = if canceled {
                        PersistentMutationTerminal::OpaqueDiscarded(token)
                    } else if failed.is_some() {
                        PersistentMutationTerminal::OpaqueFailed(token)
                    } else {
                        PersistentMutationTerminal::OpaqueSucceeded(token)
                    };
                    self.after_persistent_mutation_terminal(window, terminal, failed)
                } else {
                    Task::none()
                };
                if activate {
                    self.status = None;
                    Task::batch([continuation, self.activate_reconciled_project(window, None)])
                } else {
                    continuation
                }
            }
            Message::SelectDestination {
                window,
                destination,
            } => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    if state.history_restore_is_busy() {
                        return Task::none();
                    }
                    state.shell.select_destination(destination);
                }
                Task::none()
            }
            Message::AppearanceSelected(mode) => {
                let callbacks = Arc::clone(&self.callbacks);
                Task::perform(
                    Self::run_blocking_operation("set appearance", move || {
                        callbacks.set_appearance(mode)
                    }),
                    move |result| Message::AppearanceFinished { mode, result },
                )
            }
            Message::AppearanceFinished { mode, result } => {
                match result {
                    Ok(appearance) => {
                        self.appearance_mode = mode;
                        self.last_appearance_generation =
                            self.last_appearance_generation.saturating_add(1);
                        self.apply_appearance(appearance);
                        self.status = None;
                    }
                    Err(error) => {
                        for native in self.windows.values_mut() {
                            if let NativeWindow::Project(state) = native {
                                append_workspace_notification(
                                    &mut state.notifications,
                                    WorkspaceNotification::error(format!(
                                        "Could not change appearance: {error}"
                                    )),
                                );
                            }
                        }
                        self.status = Some(DesktopStatus::Error(error));
                    }
                }
                Task::none()
            }
            Message::BeforeRightClick(id) => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id) {
                    state.suppress_next_context_menu_dismissal = false;
                }
                self.dismiss_context_menus(id)
            }
            Message::FocusWindowState {
                window: id,
                focused,
                maximized,
            } => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id) else {
                    return Task::none();
                };
                let now = state.shell.destination() == RibbonDestination::Editor
                    && state
                        .workspace
                        .as_ref()
                        .is_some_and(|w| w.editor().expanded_pane().is_some());
                if now != focused {
                    return Task::none();
                }
                let hide = focused && maximized;
                if hide == state.focus_titlebar_hidden {
                    return Task::none();
                }
                state.focus_titlebar_hidden = hide;
                focus_window_decorations(id, maximized)
            }
            Message::ExitWithoutSaving(id) => {
                let Some(NativeWindow::Project(state)) = self.windows.get(&id) else {
                    return Task::none();
                };
                if !self.close_failures.contains_key(&state.project.window) {
                    return Task::none();
                }
                let project = state.project.project.clone();
                let callbacks = Arc::clone(&self.callbacks);
                self.closing_windows.insert(id);
                Task::perform(
                    Self::run_blocking_operation("exit without saving", move || {
                        callbacks.close_clean_project(project)
                    }),
                    move |result| Message::ProjectCloseFinished {
                        window: id,
                        result: Ok(ProjectionRun {
                            projected: BTreeMap::new(),
                            result: result.map(|_| CloseCompletion {
                                snapshot: None,
                                result: Ok(()),
                            }),
                        }),
                    },
                )
            }
            Message::RetryClose(window) => self.close_window(window),
            Message::CancelClose(window) => {
                self.closing_windows.remove(&window);
                self.status = None;
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    state.autosave.close_after_save = false;
                    self.close_failures.remove(&state.project.window);
                }
                Task::none()
            }
            Message::ProjectCloseFinished { window, result } => {
                let run = match result {
                    Ok(run) => run,
                    Err(error) => ProjectionRun {
                        projected: BTreeMap::new(),
                        result: Err(error),
                    },
                };
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    state.autosave.record_projected(run.projected);
                }
                match run.result {
                    Ok(completion) => {
                        if let Some(snapshot) = completion.snapshot
                            && let Some(NativeWindow::Project(state)) =
                                self.windows.get_mut(&window)
                        {
                            Self::accept_persistence_snapshot(state, snapshot);
                        }
                        match completion.result {
                            Ok(()) => {
                                self.status = None;
                                self.finish_close(window)
                            }
                            Err(error) => {
                                self.status = None;
                                self.closing_windows.remove(&window);
                                if let Some(NativeWindow::Project(state)) =
                                    self.windows.get(&window)
                                {
                                    self.close_failures.insert(state.project.window, error);
                                }
                                Task::none()
                            }
                        }
                    }
                    Err(error) => {
                        self.status = None;
                        self.closing_windows.remove(&window);
                        if let Some(NativeWindow::Project(state)) = self.windows.get(&window) {
                            self.close_failures.insert(state.project.window, error);
                        }
                        Task::none()
                    }
                }
            }
        }
    }

    fn view(&self, id: window::Id) -> Element<'_, Message> {
        crate::shortcut_router::set_labels(&self.keybindings);
        let recording = matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.workspace.as_ref().is_some_and(|w| w.settings().shortcut_recording.is_some()));
        let context = match self.windows.get(&id) {
            Some(NativeWindow::Project(state))
                if state.shell.destination() == RibbonDestination::Cards =>
            {
                parchmint_preferences::ShortcutScope::Overview
            }
            Some(NativeWindow::Project(state))
                if matches!(
                    state.shell.destination(),
                    RibbonDestination::Editor | RibbonDestination::GlobalSearch
                ) =>
            {
                parchmint_preferences::ShortcutScope::Editor
            }
            _ => parchmint_preferences::ShortcutScope::Global,
        };
        crate::shortcut_router::route(
            crate::right_click::before_right_click(self.view_content(id), move |_| {
                Message::BeforeRightClick(id)
            }),
            &self.keybindings,
            context,
            recording,
            move |command| Message::Shortcut {
                window: id,
                command,
            },
            move |binding| Message::ShortcutCaptured {
                window: id,
                binding,
            },
        )
    }

    fn view_content(&self, id: window::Id) -> Element<'_, Message> {
        let base: Element<'_, Message> = match self.windows.get(&id) {
            Some(NativeWindow::Launcher) => self.launcher_view(id),
            Some(NativeWindow::Project(state)) => state.workspace.as_deref().map_or_else(
                || {
                    legacy_project_surface(
                        id,
                        state.project.project.display().to_string(),
                        state.shell.destination(),
                        self.close_failures.get(&state.project.window).cloned(),
                        self.status.as_deref().map(str::to_owned),
                    )
                },
                |workspace| {
                    Self::typed_project_view(
                        id,
                        workspace,
                        &state.editor_hosts,
                        state.spelling_menu.as_ref(),
                        state.shell.destination(),
                        state.shell.layout(),
                        [
                            state
                                .shell
                                .inspector_section_is_expanded(crate::InspectorSection::Synopsis),
                            state
                                .shell
                                .inspector_section_is_expanded(crate::InspectorSection::Metadata),
                            state
                                .shell
                                .inspector_section_is_expanded(crate::InspectorSection::Comments),
                        ],
                        self.appearance,
                        self.close_failures
                            .get(&state.project.window)
                            .map(String::as_str),
                        &state.notifications,
                        state.notification_drawer_open,
                        self.github_status_label(id),
                    )
                },
            ),
            None => container(text("Opening ParchMint…"))
                .center(Length::Fill)
                .into(),
        };
        if let Some(panel) = self.github_panel(id) {
            return stack![crate::focus::input_scope(base, false), panel].into();
        }
        let base = if self.project_chooser == Some(id) {
            base.map(|message| match message {
                Message::ProjectSurface {
                    message: ProjectSurfaceMessage::ShowProjectChooser,
                    ..
                } => Message::CloseProjectChooser,
                message => message,
            })
        } else {
            base
        };
        let base = crate::focus::input_scope(
            base,
            self.project_chooser != Some(id) || !self.creating_project,
        );
        if self.project_chooser != Some(id) {
            // Keep the underlying widget tree when the project menu opens,
            // including search scroll positions and text-field focus.
            return stack![base].into();
        }
        let theme = ParchMintTheme::new(self.appearance);
        if !self.creating_project {
            use crate::icons::Icon;
            let menu_button = |symbol, label: String, message| {
                button(
                    row![
                        crate::icons::icon(symbol),
                        text(label)
                            .size(13)
                            .color(theme.palette().primary_text)
                            .wrapping(text::Wrapping::WordOrGlyph)
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .padding([8, 10])
                .on_press_maybe((!self.opening_project).then_some(message))
                .style(move |_, status| {
                    components::button_style(
                        theme,
                        ButtonKind::Quiet,
                        components::button_interaction(status, false),
                    )
                })
            };
            let mut items = column![
                menu_button(
                    Icon::NewProject,
                    "Create Project".into(),
                    Message::ShowNewProject
                ),
                menu_button(
                    Icon::OpenProject,
                    "Open Project".into(),
                    Message::ChooseOpenProject
                ),
            ]
            .spacing(2);
            if self.callbacks.github_available() {
                use github_workflow::Action;
                if let Some(status) = self.github_status(id) {
                    items = items.push(
                        if status == parchmint_ui_api::GitHubSyncStatus::Disconnected {
                            menu_button(
                                Icon::Link,
                                "Connect GitHub".into(),
                                Message::GitHub(id, Action::Connect),
                            )
                        } else {
                            menu_button(
                                Icon::Refresh,
                                "GitHub Sync".into(),
                                Message::GitHub(id, Action::Manage),
                            )
                        },
                    );
                }
                items = items.push(menu_button(
                    Icon::OpenProject,
                    "Open from GitHub".into(),
                    Message::GitHub(id, Action::Open),
                ));
            }
            if !self.launcher.recent_projects().is_empty() {
                items = items.push(container(iced::widget::rule::horizontal(1)).padding([6, 10]));
                items = items.push(
                    container(
                        text("RECENT PROJECTS")
                            .size(11)
                            .color(theme.palette().secondary_text),
                    )
                    .padding([8, 10]),
                );
                for project in self.launcher.recent_projects() {
                    items = items.push(crate::stationary_tooltip::tooltip(
                        menu_button(
                            Icon::Project,
                            project.name().to_owned(),
                            Message::OpenRecentProject(PathBuf::from(project.path())),
                        ),
                        container(text(project.path().to_owned()).size(12)).padding([4, 6]),
                        components::surface(
                            theme,
                            components::Surface::Elevated,
                            Interaction::Rest,
                        ),
                    ));
                }
            }

            let menu = container(crate::scroll_gate::smooth(
                iced::widget::scrollable(items).height(Length::Shrink),
            ))
            .width(280)
            .max_height(420)
            .padding(5)
            .style(move |_| {
                components::surface(theme, components::Surface::Elevated, Interaction::Rest)
            });
            return stack![
                base,
                crate::hierarchy_drag::pass_through_release(Message::CloseProjectChooser),
                container(opaque(crate::motion::enter("projects-menu", menu)))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding(iced::Padding {
                        top: 48.0,
                        left: 6.0,
                        right: 12.0,
                        bottom: 12.0
                    })
            ]
            .into();
        }
        let backdrop = iced::widget::mouse_area(
            container(Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(move |_| iced::widget::container::Style {
                    background: Some(theme.palette().scrim.scale_alpha(0.4).into()),
                    ..Default::default()
                }),
        )
        .on_press(Message::CloseProjectChooser);
        let panel = container(
            column![
                row![
                    text("Projects").size(18),
                    Space::new().width(Length::Fill),
                    button(
                        container(crate::icons::icon_sized(crate::icons::Icon::Close, 22))
                            .center(Length::Fill)
                    )
                    .width(32)
                    .height(32)
                    .padding(0)
                    .style(move |_, status| components::button_style(
                        theme,
                        ButtonKind::Quiet,
                        components::button_interaction(status, false)
                    ))
                    .on_press_maybe(
                        (!self.opening_project).then_some(Message::CloseProjectChooser)
                    ),
                ]
                .align_y(iced::alignment::Vertical::Center),
                project_chooser_content(
                    self.launcher.recent_projects(),
                    self.launcher.new_project(),
                    self.creating_project,
                    self.opening_project,
                    self.status.as_deref().map(str::to_owned),
                    true,
                    None
                ),
            ]
            .spacing(12),
        )
        .width(480)
        .height(if self.creating_project {
            350
        } else {
            180 + 100 * self.launcher.recent_projects().len().min(3) as u32
        })
        .padding(20)
        .style(move |_| components::surface(theme, components::Surface::Dialog, Interaction::Rest));
        iced::widget::stack![
            base,
            backdrop,
            container(iced::widget::opaque(crate::motion::enter(
                "project-chooser",
                panel
            )))
            .center(Length::Fill)
        ]
        .into()
    }

    fn title(&self, id: window::Id) -> String {
        match self.windows.get(&id) {
            Some(NativeWindow::Launcher) | None => "ParchMint".to_owned(),
            Some(NativeWindow::Project(state)) => state
                .project
                .project_ui
                .as_ref()
                .map(|project| project.snapshot.project.display_title.as_str())
                .filter(|title| !title.trim().is_empty())
                .or_else(|| {
                    state
                        .project
                        .project
                        .file_name()
                        .and_then(|name| name.to_str())
                })
                .map_or_else(
                    || "ParchMint".to_owned(),
                    |title| format!("{title} — ParchMint"),
                ),
        }
    }

    fn theme(&self, _id: window::Id) -> Theme {
        ParchMintTheme::new(self.appearance).iced_theme()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            window::close_requests().map(Message::CloseRequested),
            event::listen_with(runtime_event),
        ];
        if self.windows.keys().any(|id| {
            self.github_status(*id)
                .is_some_and(|status| status != parchmint_ui_api::GitHubSyncStatus::Disconnected)
        }) {
            subscriptions.push(
                iced::time::every(Duration::from_millis(750)).map(|_| Message::GitHubStatusTick),
            );
        }
        if let Some(deadline) = self
            .windows
            .values()
            .filter_map(|window| match window {
                NativeWindow::Project(state) => state.next_timer_deadline(),
                NativeWindow::Launcher => None,
            })
            .min()
        {
            subscriptions.push(Subscription::run_with(deadline, deadline_ticks));
        }
        if self.windows.values().any(|window| matches!(window, NativeWindow::Project(state) if state.workspace.as_ref().is_some_and(|workspace| workspace.assistant_history_check_pending()))) {
            subscriptions.push(iced::time::every(Duration::from_millis(250)).map(|_| Message::AssistantHistoryTick));
        }
        if self.windows.values().any(|window| {
            matches!(window, NativeWindow::Project(state)
            if state.workspace.as_ref().is_some_and(|workspace|
                matches!(workspace.assistant_tab(), crate::AssistantDockTab::Ask | crate::AssistantDockTab::Research)
                    && workspace.assistant_thread(workspace.assistant_tab())
                        .is_some_and(|thread| thread.pending.is_some())))
        }) {
            subscriptions.push(
                iced::time::every(Duration::from_millis(100))
                    .map(|_| Message::AssistantProgressTick),
            );
        }
        // Cursor moves matter while dragging a splitter or selecting text.
        // Avoid rebuilding the editor surface for ordinary pointer motion.
        if self.windows.values().any(
            |window| matches!(window, NativeWindow::Project(state) if state.resizing.is_some() || state.pointer_down),
        ) {
            subscriptions.push(event::listen_with(resize_event));
        }
        if self.capture.is_some() {
            // Keep an otherwise idle native window redrawing until capture.
            // Wakeups do not count as completed frames.
            subscriptions
                .push(iced::time::every(Duration::from_millis(32)).map(|_| Message::CaptureWake));
            // A timer can fire while the native renderer still holds the
            // loading frame. Count completed draws of the capture window.
            subscriptions.push(event::listen_raw(|event, _, window| {
                matches!(event, Event::Window(window::Event::RedrawRequested(_)))
                    .then_some(Message::CaptureFrameTick(window))
            }));
        }
        if self.appearance_mode == AppearanceMode::System {
            #[cfg(target_os = "linux")]
            subscriptions.push(streamed_appearance_subscription(
                self.appearance_mode,
                linux_portal_appearance_events,
            ));
            #[cfg(not(target_os = "linux"))]
            subscriptions.push(iced::system::theme_changes().map(Message::SystemThemeMode));
        }
        subscriptions.push(preference_change_subscription(Arc::clone(
            &self.preference_changes,
        )));
        Subscription::batch(subscriptions)
    }

    fn application_errors(&self) -> BTreeMap<String, String> {
        let mut errors = self.github_application_errors();
        if let Some(DesktopStatus::Error(message)) = &self.status {
            errors.insert("status".to_owned(), message.clone());
        }
        for (window, error) in &self.close_failures {
            errors.insert(
                format!("close:{window:?}"),
                format!("could not save before closing: {error}"),
            );
        }
        for (id, window) in &self.windows {
            let NativeWindow::Project(state) = window else {
                continue;
            };
            if let Some(crate::ProjectModal::Error { title, detail }) = state
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.modal())
            {
                errors.insert(format!("modal:{id:?}"), format!("{title}: {detail}"));
            }
            if let Some(workspace) = state.workspace.as_ref() {
                for (operation, error) in [
                    ("history", workspace.history().error()),
                    ("search", workspace.global_search().error()),
                    ("recovery", workspace.recovery().error()),
                ] {
                    if let Some(error) = error {
                        errors.insert(format!("{operation}:{id:?}"), error.to_owned());
                    }
                }
            }
            for pane in [EditorPane::Primary, EditorPane::Companion] {
                if let Some(crate::iced_editor_surface::EditorPaneSlot::State(
                    crate::iced_editor_surface::EditorCenterPaneState::Error(error),
                )) = state.editor_hosts.slot(pane)
                {
                    errors.insert(format!("editor:{id:?}:{pane:?}"), error.clone());
                }
            }
            for notification in &state.notifications {
                if notification.kind == NotificationKind::Error {
                    errors.insert(
                        format!("notification:{id:?}:{}", notification.id),
                        notification.message.clone(),
                    );
                }
            }
        }
        errors
    }

    fn capture_after_settled_frame(&mut self, drawn_window: window::Id) -> Task<Message> {
        if self.capture.is_some() {
            let errors = self.application_errors();
            if !errors.is_empty() {
                return self
                    .finish_capture(Err(errors.into_values().collect::<Vec<_>>().join("; ")));
            }
        }
        let Some(capture) = self.capture.as_mut() else {
            return Task::none();
        };
        let Some(window) = capture.window else {
            return Task::none();
        };
        if window != drawn_window || !capture.window_opened || capture.screenshot_requested {
            return Task::none();
        }
        if let Some(NativeWindow::Project(state)) = self.windows.get(&window)
            && let Some(workspace) = state.workspace.as_ref()
            && (!capture.workspace_loaded
                || workspace.has_pending_tasks()
                || matches!(workspace.content_state(), crate::ContentState::Loading)
                || (matches!(workspace.content_state(), crate::ContentState::Ready)
                    && [EditorPane::Primary, EditorPane::Companion]
                        .iter()
                        .any(|pane| {
                            workspace
                                .editor()
                                .pane(*pane)
                                .active_document()
                                .is_some_and(|active| {
                                    state.mounted_documents.get(pane).is_none_or(|document| {
                                        stable_id_string(document.as_bytes()) != active
                                    })
                                })
                        })))
        {
            capture.settled_frames = 0;
            return Task::none();
        }
        if let NativeCaptureTarget::Project(destination) = capture.request.target
            && let Some(NativeWindow::Project(state)) = self.windows.get(&window)
            && (!capture.destination_applied
                || if destination == RibbonDestination::GlobalSearch {
                    !state.shell.global_search_is_open()
                        || state.shell.destination() != RibbonDestination::Editor
                } else {
                    state.shell.destination() != destination
                })
        {
            capture.destination_applied = true;
            capture.settled_frames = 0;
            let navigation = self.update_project_surface(
                window,
                ProjectSurfaceMessage::Navigate(
                    if destination == RibbonDestination::GlobalSearch {
                        RibbonDestination::Editor
                    } else {
                        destination
                    },
                ),
            );
            return if destination == RibbonDestination::GlobalSearch {
                Task::batch([
                    navigation,
                    self.update_project_surface(
                        window,
                        ProjectSurfaceMessage::Project(ProjectMessage::ShowGlobalSearch),
                    ),
                ])
            } else {
                navigation
            };
        }
        capture.settled_frames = capture.settled_frames.saturating_add(1);
        if capture.settled_frames < capture.request.settled_frames {
            return Task::none();
        }
        capture.screenshot_requested = true;
        window::screenshot(window).map(Message::CaptureScreenshot)
    }

    fn encode_capture(&mut self, screenshot: window::Screenshot) -> Task<Message> {
        let Some(capture) = self.capture.as_ref() else {
            return Task::none();
        };
        let output_path = capture.request.output_path.clone();
        let actual = (screenshot.size.width, screenshot.size.height);
        let bytes = screenshot.rgba.to_vec();
        Task::perform(
            Self::run_blocking_operation("encode native capture", move || {
                encode_capture_png(&output_path, actual, bytes)?;
                Ok(NativeCapturePng {
                    output_path,
                    physical_size: actual,
                })
            }),
            Message::CaptureEncoded,
        )
    }

    fn finish_capture(&mut self, result: Result<NativeCapturePng, String>) -> Task<Message> {
        let Some(capture) = self.capture.take() else {
            return Task::none();
        };
        match result {
            Ok(png) => {
                let requested = capture.request.requested_physical_size();
                let strict_error = strict_size_error(&capture.request, &png);
                println!(
                    "native capture written: {} ({}x{} RGBA; requested {}x{} at {}x)",
                    png.output_path.display(),
                    png.physical_size.0,
                    png.physical_size.1,
                    requested.0,
                    requested.1,
                    capture.request.scale(),
                );
                *capture
                    .request
                    .completion
                    .lock()
                    .expect("native capture completion mutex poisoned") =
                    Some(strict_error.map_or_else(|| Ok(png), Err));
                if capture.request.exit_after_capture {
                    iced::exit()
                } else {
                    Task::none()
                }
            }
            Err(error) => {
                eprintln!("native capture failed: {error}");
                *capture
                    .request
                    .completion
                    .lock()
                    .expect("native capture completion mutex poisoned") = Some(Err(error.clone()));
                self.status = Some(DesktopStatus::Error(format!(
                    "Native capture failed: {error}"
                )));
                iced::exit()
            }
        }
    }

    fn capability_for_window(&self, id: window::Id) -> Option<WindowCapability> {
        match self.windows.get(&id) {
            Some(NativeWindow::Launcher) => Some(LAUNCHER_CAPABILITY),
            Some(NativeWindow::Project(state)) => Some(state.project.window),
            None => None,
        }
    }

    fn save_keybindings(
        &mut self,
        id: window::Id,
        bindings: parchmint_preferences::Keybindings,
    ) -> Task<Message> {
        if self.keybindings_busy {
            return Task::none();
        }
        if let Err(error) = parchmint_preferences::validate_keybindings(&bindings) {
            if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                && let Some(workspace) = state.workspace.as_mut()
            {
                workspace.shortcut_settings_mut().shortcut_error = Some(error);
            }
            return Task::none();
        }
        self.keybindings_busy = true;
        let callbacks = Arc::clone(&self.callbacks);
        let save = bindings.clone();
        Task::perform(
            Self::run_blocking_operation("save keyboard shortcuts", move || {
                callbacks.set_keybindings(save)
            }),
            move |result| Message::KeybindingsFinished {
                bindings: bindings.clone(),
                result,
            },
        )
    }

    fn activate_shortcut(&mut self, id: window::Id, command: &str) -> Task<Message> {
        if self.project_chooser == Some(id) || self.github_has_panel(id) {
            return Task::none();
        }
        if matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.history_restore_is_busy())
        {
            return Task::none();
        }
        let editing = matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if matches!(state.shell.destination(), RibbonDestination::Editor | RibbonDestination::GlobalSearch));
        if matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.shell.focus_is_trapped())
            && command != "view.next-region"
        {
            return Task::none();
        }
        if !editing
            && (command.starts_with("format.") && command != "format.styles"
                || command.starts_with("tab.")
                || matches!(
                    command,
                    "search.local"
                        | "search.replace"
                        | "search.next"
                        | "search.previous"
                        | "view.focus"
                ))
        {
            return Task::none();
        }
        let outlining = editing
            || matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.shell.destination() == RibbonDestination::Cards);
        if !outlining
            && (command.starts_with("edit.")
                || command.starts_with("outline.") && command != "outline.fields"
                || command == "view.explorer")
        {
            return Task::none();
        }
        if !editing && command == "view.comments" {
            return Task::none();
        }
        let capability = self.capability_for_window(id);
        match command {
            "view.editor" | "view.overview" | "view.history" | "view.deleted" | "view.export"
            | "view.settings" => {
                let destination = match command {
                    "view.editor" => RibbonDestination::Editor,
                    "view.overview" => RibbonDestination::Cards,
                    "view.history" => RibbonDestination::History,
                    "view.deleted" => RibbonDestination::RecentlyDeleted,
                    "view.export" => RibbonDestination::Export,
                    _ => RibbonDestination::Settings,
                };
                self.update_project_surface(id, ProjectSurfaceMessage::Navigate(destination))
            }
            "file.projects" => {
                self.update_project_surface(id, ProjectSurfaceMessage::ShowProjectChooser)
            }
            "view.explorer" => {
                self.update_project_surface(id, ProjectSurfaceMessage::ToggleExplorer)
            }
            "view.comments" => {
                self.update_project_surface(id, ProjectSurfaceMessage::ToggleInspector)
            }
            "view.next-region" | "outline.rename" => self.runtime_event(
                id,
                crate::shortcut_router::canonical_event(&parchmint_preferences::Shortcut::new(
                    if command == "outline.rename" {
                        "F2"
                    } else {
                        "F6"
                    },
                    0,
                )),
                true,
            ),
            "zoom.in" | "zoom.out" | "zoom.reset" => {
                let value = match command {
                    "zoom.in" => (self.ui_zoom_percent + 10).min(150),
                    "zoom.out" => self.ui_zoom_percent.saturating_sub(10).max(75),
                    _ => 100,
                };
                self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::Project(ProjectMessage::SetUiZoom(value)),
                )
            }
            "format.styles" | "outline.fields" => self.update_project_surface(
                id,
                ProjectSurfaceMessage::Project(ProjectMessage::ManageSettings(
                    if command == "format.styles" {
                        crate::SettingsCategory::Styles
                    } else {
                        crate::SettingsCategory::Metadata
                    },
                )),
            ),
            "outline.delete" => {
                let allowed = matches!(self.windows.get(&id), Some(NativeWindow::Project(state))
                    if state.shell.destination() == RibbonDestination::Cards
                        || (editing && state.shell.focus_target() == crate::FocusTarget::Explorer));
                if allowed {
                    self.update_project_surface(
                        id,
                        ProjectSurfaceMessage::Project(ProjectMessage::DeleteSelection),
                    )
                } else {
                    Task::none()
                }
            }
            "outline.document"
            | "outline.group"
            | "outline.next-document"
            | "outline.next-group" => {
                let Some(NativeWindow::Project(state)) = self.windows.get(&id) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_ref() else {
                    return Task::none();
                };
                let parent_id = workspace
                    .outline_creation_parent_id()
                    .unwrap_or(workspace.cards().section_id())
                    .to_owned();
                self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::Project(ProjectMessage::RequestCreateHierarchy {
                        parent_id,
                        kind: if matches!(command, "outline.document" | "outline.next-document") {
                            crate::HierarchyItemKind::Document
                        } else {
                            crate::HierarchyItemKind::Group
                        },
                    }),
                )
            }
            "format.comment" => self.update_project_surface(
                id,
                ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::BeginComment),
            ),
            "view.focus" | "search.local" | "search.replace" | "tab.close" | "tab.next"
            | "tab.previous" | "search.next" | "search.previous" => {
                let Some(NativeWindow::Project(state)) = self.windows.get(&id) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_ref() else {
                    return Task::none();
                };
                let pane = workspace.editor().focused_pane();
                let editor = workspace.editor().pane(pane);
                let message = match command {
                    "view.focus" => crate::EditorMessage::TogglePaneFocus(pane),
                    "search.local" | "search.replace" => crate::EditorMessage::OpenLocalFind,
                    "search.next" => crate::EditorMessage::NavigateFind(crate::FindDirection::Next),
                    "search.previous" => {
                        crate::EditorMessage::NavigateFind(crate::FindDirection::Previous)
                    }
                    "tab.close" => {
                        let Some(document_id) = editor.active_document().map(str::to_owned) else {
                            return Task::none();
                        };
                        crate::EditorMessage::CloseTab { pane, document_id }
                    }
                    _ => {
                        let tabs = editor.tabs();
                        if tabs.is_empty() {
                            return Task::none();
                        }
                        let index = tabs
                            .iter()
                            .position(|tab| Some(tab.id()) == editor.active_document())
                            .unwrap_or(0);
                        let index = (index
                            + if command == "tab.next" {
                                1
                            } else {
                                tabs.len() - 1
                            })
                            % tabs.len();
                        crate::EditorMessage::ActivateTab {
                            pane,
                            document_id: tabs[index].id().to_owned(),
                        }
                    }
                };
                let task = self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(message)),
                );
                if command == "search.replace" {
                    return Task::batch([
                        task,
                        self.update_project_surface(
                            id,
                            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                                crate::EditorMessage::SetReplaceVisible(true),
                            )),
                        ),
                    ]);
                }
                task
            }
            "edit.select-all" => Task::none(),
            "search.global" => self.update_project_surface(
                id,
                ProjectSurfaceMessage::Project(ProjectMessage::ShowGlobalSearch),
            ),
            "file.new-tab" => {
                let pane = match self.windows.get(&id) {
                    Some(NativeWindow::Project(state)) if !state.shell.focus_is_trapped() => state
                        .workspace
                        .as_ref()
                        .map(|workspace| workspace.editor().focused_pane()),
                    _ => None,
                };
                pane.map_or_else(Task::none, |pane| {
                    self.update_project_surface(
                        id,
                        ProjectSurfaceMessage::Project(ProjectMessage::NewDraft(pane)),
                    )
                })
            }
            "file.new" => {
                self.creating_project = true;
                if matches!(self.windows.get(&id), Some(NativeWindow::Project(_))) {
                    self.project_chooser = Some(id);
                }
                Task::none()
            }
            "file.open" => capability.map_or_else(Task::none, |capability| {
                self.choose_directory(false, capability)
            }),
            "file.save" => self.update_project_surface(
                id,
                ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                    crate::EditorMessage::Save,
                )),
            ),
            "file.close" => self.close_window(id),
            "edit.copy" | "edit.cut" | "edit.paste" | "edit.paste-plain" => {
                let tree_message = self
                    .windows
                    .get(&id)
                    .and_then(|window| {
                        let NativeWindow::Project(state) = window else {
                            return None;
                        };
                        (state.shell.focus_target() == crate::FocusTarget::Explorer).then(|| {
                            match command {
                                "edit.copy" => Some(ProjectMessage::CopySelection),
                                "edit.cut" => Some(ProjectMessage::CutSelection),
                                "edit.paste" | "edit.paste-plain" => state
                                    .workspace
                                    .as_ref()
                                    .and_then(|workspace| workspace.clipboard_paste_destination())
                                    .map(|destination| ProjectMessage::PasteSelection {
                                        destination,
                                    }),
                                _ => unreachable!("clipboard command was matched above"),
                            }
                        })
                    })
                    .flatten();
                let explorer_has_focus = self.windows.get(&id).is_some_and(|window| {
                    matches!(
                        window,
                        NativeWindow::Project(state)
                            if state.shell.focus_target() == crate::FocusTarget::Explorer
                    )
                });
                if explorer_has_focus {
                    if command == "edit.paste-plain" {
                        return Task::none();
                    }
                    return tree_message.map_or_else(Task::none, |message| {
                        self.update_project_surface(id, ProjectSurfaceMessage::Project(message))
                    });
                }
                if !editing {
                    return Task::none();
                }
                let intent = match command {
                    "edit.copy" => MountedEditorClipboardIntent::Copy,
                    "edit.cut" => MountedEditorClipboardIntent::Cut,
                    "edit.paste-plain" => MountedEditorClipboardIntent::PasteWithoutFormatting,
                    _ => MountedEditorClipboardIntent::Paste,
                };
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id) else {
                    return Task::none();
                };
                let Some(workspace) = state.workspace.as_ref() else {
                    return Task::none();
                };
                let pane = workspace.editor().focused_pane();
                let Some(view) = state
                    .editor_bindings
                    .get(&pane)
                    .map(MountedEditorBinding::view)
                else {
                    return Task::none();
                };
                Self::clipboard_task(id, state, pane, view, intent).unwrap_or_else(|error| {
                    self.status = Some(DesktopStatus::Error(error));
                    Task::none()
                })
            }
            "edit.undo" | "edit.redo" => {
                let project_surface_has_focus = self.windows.get(&id).is_some_and(|window| {
                    matches!(
                        window,
                        NativeWindow::Project(state)
                            if matches!(
                                state.shell.focus_target(),
                                crate::FocusTarget::Explorer
                                    | crate::FocusTarget::Inspector
                                    | crate::FocusTarget::StatusBar
                                    | crate::FocusTarget::ModeSwitch
                            )
                    )
                });
                if !project_surface_has_focus && editing {
                    self.update_project_surface(
                        id,
                        ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                            if command == "edit.undo" {
                                crate::EditorMessage::Undo
                            } else {
                                crate::EditorMessage::Redo
                            },
                        )),
                    )
                } else {
                    self.update_project_surface(
                        id,
                        ProjectSurfaceMessage::Project(if command == "edit.undo" {
                            ProjectMessage::UndoProject
                        } else {
                            ProjectMessage::RedoProject
                        }),
                    )
                }
            }
            command if command.starts_with("format.") => {
                if !matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if matches!(state.shell.focus_target(), crate::FocusTarget::EditorDocument(_) | crate::FocusTarget::FormattingToolbar))
                {
                    return Task::none();
                }
                let Some(command) = crate::shortcut_router::formatting_command(command) else {
                    return Task::none();
                };
                self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                        crate::EditorMessage::Format(command),
                    )),
                )
            }
            _ => {
                self.status = Some(DesktopStatus::Error(format!(
                    "Unknown keyboard shortcut command: {command}"
                )));
                Task::none()
            }
        }
    }

    fn runtime_event(
        &mut self,
        id: window::Id,
        event: Event,
        accelerator_fallback: bool,
    ) -> Task<Message> {
        if matches!(event, Event::Window(window::Event::Focused)) {
            self.request_github_probe(id);
            return Task::none();
        }
        if self.github_has_panel(id) {
            return match event {
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => self.update_github(id, github_workflow::Action::Close),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Tab),
                    modifiers,
                    ..
                }) if accelerator_fallback => {
                    if modifiers.shift() {
                        iced::widget::operation::focus_previous()
                    } else {
                        iced::widget::operation::focus_next()
                    }
                }
                _ => Task::none(),
            };
        }
        if matches!(event, Event::Keyboard(keyboard::Event::KeyPressed { .. }))
            && matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.history_restore_is_busy())
        {
            return Task::none();
        }
        if !accelerator_fallback
            && matches!(&event, Event::Keyboard(keyboard::Event::KeyPressed { key, .. }) if *key != keyboard::Key::Named(keyboard::key::Named::Escape))
        {
            return Task::none();
        }
        // Overlay widgets retain their contents until the exit animation completes.
        // Their captured Escape must not also dispatch an immediate native dismissal.
        if !accelerator_fallback
            && matches!(&event, Event::Keyboard(keyboard::Event::KeyPressed { key, .. }) if *key == keyboard::Key::Named(keyboard::key::Named::Escape))
            && matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.workspace.as_ref().is_some_and(|workspace| workspace.modal().is_some() || workspace.has_context_menu() || workspace.editor().pending_delete_note().is_some() || workspace.editor().link_editor().is_open() || workspace.editor().editing_comment_message().is_some() || [EditorPane::Primary, EditorPane::Companion].into_iter().any(|pane| workspace.editor().comment_composer(pane).is_some())))
        {
            return Task::none();
        }
        if self.project_chooser == Some(id) {
            if let Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Tab),
                modifiers,
                ..
            }) = &event
            {
                return if modifiers.shift() {
                    iced::widget::operation::focus_previous()
                } else {
                    iced::widget::operation::focus_next()
                };
            }
            if matches!(
                &event,
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                })
            ) {
                return self.update_inner(Message::CloseProjectChooser);
            }
            return Task::none();
        }
        if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
            && let Some(workspace) = state.workspace.as_mut()
        {
            match &event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    state.pointer_down = state.shell.destination() == RibbonDestination::Editor;
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if state.pointer_down => {
                    workspace.editor_mut().set_pointer_selection_active(true);
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                | Event::Mouse(mouse::Event::CursorLeft)
                | Event::Window(window::Event::Unfocused) => {
                    state.pointer_down = false;
                    workspace.editor_mut().set_pointer_selection_active(false);
                }
                _ => {}
            }
        }
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        ) && self.windows.get(&id).is_some_and(|window| {
            matches!(window, NativeWindow::Project(state) if state.spelling_menu.is_some()
                || state
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.has_context_menu()))
        }) {
            // Explorer and spelling menus each compose their own backdrop.
            // Scheduling a second window-wide dismissal races an action button
            // and can discard its command before it reaches the reducer.
            return Task::none();
        }
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right))
        ) {
            return Task::none();
        }
        if matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_))) {
            // Let the widget tree consume this press first: a context-menu
            // action or a new secondary-click must not be preempted by the
            // window-wide dismissal. The follow-up message runs afterwards.
            return Task::perform(async {}, move |_| Message::DismissContextMenus {
                window: id,
            });
        }
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                | Event::Mouse(mouse::Event::CursorLeft)
                | Event::Window(window::Event::Unfocused)
        ) && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
            && state.resizing.take().is_some()
        {
            return Task::none();
        }
        if matches!(
            event,
            Event::Mouse(mouse::Event::CursorLeft) | Event::Window(window::Event::Unfocused)
        ) {
            if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                && let Some(workspace) = state.workspace.as_mut()
            {
                workspace.update(ProjectMessage::CancelHierarchyDrag);
                workspace.update(ProjectMessage::CancelMetadataFieldDrag);
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::CancelTabDrag);
            }
            return Task::none();
        }
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
        ) {
            return Task::perform(async {}, move |_| Message::FinishHierarchyDrag {
                window: id,
            });
        }
        if let Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat: false,
            ..
        }) = &event
        {
            if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                && let Some(workspace) = state.workspace.as_mut()
                && workspace.hierarchy_rename().is_some()
            {
                workspace.update(ProjectMessage::CancelHierarchyRename);
                state.shell.focus(crate::FocusTarget::Explorer);
                return iced::widget::operation::focus(
                    crate::focus::region_id(crate::F6Region::Explorer)
                        .expect("Explorer has a stable F6 region"),
                );
            }
            let cancel_pointer_interaction =
                matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                    && self.windows.get(&id).is_some_and(|window| {
                        let NativeWindow::Project(state) = window else {
                            return false;
                        };
                        state.workspace.as_ref().is_some_and(|workspace| {
                            workspace.hierarchy_drag_source().is_some()
                                || workspace.settings().metadata_drag_source().is_some()
                                || workspace.has_context_menu()
                                || [EditorPane::Primary, EditorPane::Companion]
                                    .into_iter()
                                    .any(|pane| workspace.editor().tab_drag_source(pane).is_some())
                        })
                    });
            if cancel_pointer_interaction {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.update(ProjectMessage::CancelHierarchyDrag);
                    workspace.update(ProjectMessage::CancelMetadataFieldDrag);
                    workspace.update(ProjectMessage::CloseHierarchyContextMenu);
                    workspace
                        .editor_mut()
                        .update(crate::EditorMessage::CancelTabDrag);
                }
                return Task::none();
            }
            if accelerator_fallback
                && matches!(key, keyboard::Key::Named(keyboard::key::Named::Enter))
            {
                let action = self.windows.get(&id).and_then(|window| {
                    let NativeWindow::Project(state) = window else {
                        return None;
                    };
                    let workspace = state.workspace.as_ref()?;
                    if !matches!(
                        workspace.modal(),
                        Some(crate::ProjectModal::FileDraft { .. })
                    ) {
                        return None;
                    }
                    match state.modal_focus {
                        ModalFocus::Draft(index) if index > 0 => workspace
                            .draft_tree()
                            .get(index - 1)
                            .map(|row| ProjectMessage::SetDraftParent(row.0.clone())),
                        ModalFocus::Confirm => Some(ProjectMessage::ConfirmFileDraft),
                        ModalFocus::Cancel => Some(ProjectMessage::DismissModal),
                        _ => None,
                    }
                });
                if let Some(action) = action {
                    return self.update_project_surface(id, ProjectSurfaceMessage::Project(action));
                }
            }
            let explorer_navigation = {
                let Some(NativeWindow::Project(state)) = self.windows.get(&id) else {
                    return Task::none();
                };
                (state.shell.focus_target() == crate::FocusTarget::Explorer)
                    .then_some(match key {
                        keyboard::Key::Named(keyboard::key::Named::ArrowUp) => {
                            Some(crate::ExplorerNavigation::Previous)
                        }
                        keyboard::Key::Named(keyboard::key::Named::ArrowDown) => {
                            Some(crate::ExplorerNavigation::Next)
                        }
                        keyboard::Key::Named(keyboard::key::Named::ArrowRight) => {
                            Some(crate::ExplorerNavigation::ExpandOrFirstChild)
                        }
                        keyboard::Key::Named(keyboard::key::Named::ArrowLeft) => {
                            Some(crate::ExplorerNavigation::CollapseOrParent)
                        }
                        _ => None,
                    })
                    .flatten()
            };
            if let Some(navigation) = explorer_navigation {
                return self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::Project(ProjectMessage::NavigateExplorer(navigation)),
                );
            }
            let enter_node = (matches!(key, keyboard::Key::Named(keyboard::key::Named::Enter))
                && !modifiers.command()
                && !modifiers.alt()
                && !modifiers.shift())
            .then(|| {
                let NativeWindow::Project(state) = self.windows.get(&id)? else {
                    return None;
                };
                if state.shell.focus_target() != crate::FocusTarget::Explorer {
                    return None;
                }
                let workspace = state.workspace.as_ref()?;
                if workspace.hierarchy_rename().is_some() {
                    return None;
                }
                workspace
                    .explorer()
                    .selected_ids()
                    .first()
                    .filter(|node| {
                        workspace
                            .explorer()
                            .row(node)
                            .is_some_and(|row| row.kind == crate::HierarchyRowKind::Document)
                    })
                    .map(|node| (*node).to_owned())
            })
            .flatten();
            if let Some(node_id) = enter_node {
                return self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::Project(ProjectMessage::OpenHierarchyNode(node_id)),
                );
            }
            let rename_node = matches!(key, keyboard::Key::Named(keyboard::key::Named::F2))
                .then(|| {
                    let NativeWindow::Project(state) = self.windows.get(&id)? else {
                        return None;
                    };
                    if state.shell.focus_target() != crate::FocusTarget::Explorer {
                        return None;
                    }
                    let workspace = state.workspace.as_ref()?;
                    workspace
                        .explorer()
                        .selected_ids()
                        .first()
                        .filter(|node| {
                            workspace
                                .explorer()
                                .row(node)
                                .is_some_and(|row| row.kind != crate::HierarchyRowKind::Root)
                        })
                        .map(|node| (*node).to_owned())
                })
                .flatten();
            if let Some(node_id) = rename_node {
                return self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::Project(ProjectMessage::BeginHierarchyRename(node_id)),
                );
            }
            if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                && let Some(workspace) = state.workspace.as_mut()
                && workspace.modal().is_none()
                && !workspace.has_context_menu()
                && workspace.editor().pending_delete_note().is_none()
                && !workspace.editor().link_editor().is_open()
                && workspace.editor().editing_comment_message().is_none()
                && ![EditorPane::Primary, EditorPane::Companion]
                    .into_iter()
                    .any(|pane| workspace.editor().comment_composer(pane).is_some())
                && let Some(still_open) = workspace.dismiss_assistant_conversations()
            {
                return iced::widget::operation::focus(if still_open {
                    crate::HarnessTarget::AssistantConversationSearch.id()
                } else {
                    crate::HarnessTarget::AssistantDraft.id()
                });
            }
            if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape)) && self.windows.get(&id).is_some_and(|w| matches!(w, NativeWindow::Project(state) if state.shell.global_search_is_open())) {
                return self.update_project_surface(id, ProjectSurfaceMessage::Project(ProjectMessage::ShowExplorer));
            }
            let local_find_open = self.windows.get(&id).is_some_and(|window| {
                let NativeWindow::Project(state) = window else {
                    return false;
                };
                state.workspace.as_ref().is_some_and(|workspace| {
                    let view = workspace
                        .editor()
                        .pane(workspace.editor().focused_pane())
                        .view();
                    workspace.editor().local_search(view).is_open()
                })
            });
            let find_message = match key {
                keyboard::Key::Named(keyboard::key::Named::Enter) if local_find_open => {
                    Some(crate::EditorMessage::NavigateFind(if modifiers.shift() {
                        crate::FindDirection::Previous
                    } else {
                        crate::FindDirection::Next
                    }))
                }
                keyboard::Key::Named(keyboard::key::Named::Escape) if local_find_open => {
                    Some(crate::EditorMessage::CloseLocalFind)
                }
                _ => None,
            };
            if let Some(message) = find_message {
                return self.update_project_surface(
                    id,
                    ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(message)),
                );
            }
        }
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id) else {
            return Task::none();
        };
        if let Event::Keyboard(keyboard::Event::KeyPressed {
            key:
                keyboard::Key::Named(
                    direction
                    @ (keyboard::key::Named::ArrowLeft | keyboard::key::Named::ArrowRight),
                ),
            ..
        }) = &event
            && let Some(workspace) = state.workspace.as_mut()
            && matches!(
                workspace.modal(),
                Some(crate::ProjectModal::FileDraft { .. })
            )
            && let ModalFocus::Draft(index) = state.modal_focus
            && index > 0
            && let Some((node, _, _, children, expanded)) =
                workspace.draft_tree().get(index - 1).cloned()
        {
            if children && expanded != (*direction == keyboard::key::Named::ArrowRight) {
                workspace.update(ProjectMessage::ToggleDraftFolder(node));
            }
            return Task::none();
        }
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = modifiers;
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::F6 | keyboard::key::Named::Tab),
                repeat: false,
                ..
            }) if state.shell.focus_is_trapped() => {
                if state.workspace.as_ref().is_some_and(|workspace| {
                    matches!(
                        workspace.modal(),
                        Some(crate::ProjectModal::ManageSettings(_))
                    )
                }) {
                    return if state.modifiers.shift() {
                        iced::widget::operation::focus_previous()
                    } else {
                        iced::widget::operation::focus_next()
                    };
                }
                if let Some(workspace) = state.workspace.as_ref()
                    && matches!(
                        workspace.modal(),
                        Some(crate::ProjectModal::FileDraft { .. })
                    )
                {
                    let locations = workspace.draft_tree().len();
                    let current = match state.modal_focus {
                        ModalFocus::Draft(index) => index,
                        ModalFocus::Cancel | ModalFocus::Discard => locations + 1,
                        ModalFocus::Confirm => locations + 2,
                    };
                    let next = if state.modifiers.shift() {
                        (current + locations + 2) % (locations + 3)
                    } else {
                        (current + 1) % (locations + 3)
                    };
                    state.modal_focus = if next <= locations {
                        ModalFocus::Draft(next)
                    } else if next == locations + 1 {
                        ModalFocus::Cancel
                    } else {
                        ModalFocus::Confirm
                    };
                } else if state.workspace.as_ref().is_some_and(|workspace| {
                    matches!(
                        workspace.modal(),
                        Some(crate::ProjectModal::SaveBeforeClosing { .. })
                    )
                }) {
                    state.modal_focus = match (state.modal_focus, state.modifiers.shift()) {
                        (ModalFocus::Cancel, false) | (ModalFocus::Discard, true) => {
                            ModalFocus::Confirm
                        }
                        (ModalFocus::Confirm, false) | (ModalFocus::Cancel, true) => {
                            ModalFocus::Discard
                        }
                        _ => ModalFocus::Cancel,
                    };
                } else {
                    state.modal_focus = state.modal_focus.next();
                }
                return iced::widget::operation::focus(state.modal_focus.id());
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::F6),
                repeat: false,
                ..
            }) if !state.shell.focus_is_trapped() => {
                state.shell.focus_next_region();
                let editing = matches!(
                    state.shell.destination(),
                    RibbonDestination::Editor | RibbonDestination::GlobalSearch
                );
                let focused = state
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.editor().expanded_pane().is_some());
                loop {
                    let visible = match state.shell.focus_region() {
                        crate::F6Region::Explorer => {
                            editing && !focused && state.shell.layout().explorer_is_visible()
                        }
                        crate::F6Region::Inspector => {
                            editing && !focused && state.shell.layout().inspector_is_visible()
                        }
                        crate::F6Region::FormattingToolbar => editing,
                        crate::F6Region::ActiveTab => editing && !focused,
                        crate::F6Region::StatusBar => !focused,
                        crate::F6Region::FocusedEditor => {
                            editing || state.shell.destination() == RibbonDestination::Cards
                        }
                        _ => true,
                    };
                    if visible {
                        break;
                    }
                    state.shell.focus_next_region();
                }
                if editing
                    && matches!(
                        state.shell.focus_target(),
                        crate::FocusTarget::EditorDocument(_)
                    )
                    && let Some(workspace) = state.workspace.as_ref()
                    && let Some(binding) = state
                        .editor_bindings
                        .get(&workspace.editor().focused_pane())
                {
                    let _ = binding.restore_focus();
                }
                return crate::focus::region_id(state.shell.focus_region())
                    .map_or_else(Task::none, iced::widget::operation::focus);
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                repeat: false,
                ..
            }) => {
                if state
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.editor().pending_delete_note().is_some())
                {
                    if let Some(workspace) = state.workspace.as_mut() {
                        workspace
                            .editor_mut()
                            .update(crate::EditorMessage::CancelDeleteNote);
                        if workspace.modal().is_none() {
                            state.shell.dismiss_dialog();
                        }
                    }
                } else if state
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.editor().editing_comment_message().is_some())
                {
                    if let Some(workspace) = state.workspace.as_mut() {
                        workspace
                            .editor_mut()
                            .update(crate::EditorMessage::CancelEditCommentMessage);
                    }
                } else if state
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.modal().is_some())
                {
                    if let Some(workspace) = state.workspace.as_mut() {
                        workspace.update(ProjectMessage::DismissModal);
                        if workspace.modal().is_none() {
                            state.shell.dismiss_dialog();
                            if state.shell.destination() == RibbonDestination::Editor
                                && let Some(binding) = state
                                    .editor_bindings
                                    .get(&workspace.editor().focused_pane())
                            {
                                let _ = binding.restore_focus();
                            }
                        }
                    }
                } else if state.spelling_menu.is_some() {
                    state.pending_spelling_menu = None;
                    state.spelling_menu = None;
                } else if let Some(workspace) = state.workspace.as_mut() {
                    let composer_open = [EditorPane::Primary, EditorPane::Companion]
                        .into_iter()
                        .any(|pane| workspace.editor().comment_composer(pane).is_some());
                    if workspace.editor().link_editor().is_open() {
                        workspace
                            .editor_mut()
                            .update(crate::EditorMessage::CancelLinkEditor);
                    } else if composer_open {
                        workspace
                            .editor_mut()
                            .update(crate::EditorMessage::CancelCommentComposer);
                    } else if accelerator_fallback
                        && state.shell.destination() == RibbonDestination::Editor
                        && let Some(pane) = workspace.editor().expanded_pane()
                    {
                        workspace
                            .editor_mut()
                            .update(crate::EditorMessage::TogglePaneFocus(pane));
                        if let Some(binding) = state.editor_bindings.get(&pane) {
                            let _ = binding.restore_focus();
                        }
                    } else {
                        workspace
                            .editor_mut()
                            .update(crate::EditorMessage::CancelCommentComposer);
                        workspace.update(ProjectMessage::CancelCut);
                    }
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => match state.resizing {
                Some(SidebarPanel::Explorer) => {
                    state
                        .shell
                        .layout_mut()
                        .resize_explorer((position.x - 48.0).max(0.0) as u32);
                }
                Some(SidebarPanel::Inspector) => {
                    let width = state
                        .shell
                        .layout
                        .requested_width()
                        .saturating_sub(position.x.max(0.0) as u32);
                    state.shell.layout_mut().resize_inspector(width);
                }
                None => {}
            },
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if state.resizing.take().is_some() {
                    return Task::none();
                }
            }
            Event::Window(window::Event::Resized(size) | window::Event::Opened { size, .. }) => {
                state
                    .shell
                    .layout_mut()
                    .resize_window(size.width as u32, size.height as u32);
                let focused = state.shell.destination() == RibbonDestination::Editor
                    && state
                        .workspace
                        .as_ref()
                        .is_some_and(|workspace| workspace.editor().expanded_pane().is_some());
                if focused || state.focus_titlebar_hidden {
                    return window::is_maximized(id).map(move |maximized| {
                        Message::FocusWindowState {
                            window: id,
                            focused,
                            maximized,
                        }
                    });
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn dismiss_context_menus(&mut self, window: window::Id) -> Task<Message> {
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            return Task::none();
        };
        // Do not compare timestamps here: Iced may dispatch the native event
        // subscription before or after the widget message for one click. A
        // one-shot flag has no ordering dependency and therefore preserves a
        // newly opened Explorer or editor menu until the next button press.
        if state.suppress_next_context_menu_dismissal {
            state.suppress_next_context_menu_dismissal = false;
            return Task::none();
        }
        state.pending_spelling_menu = None;
        state.spelling_menu = None;
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.update(ProjectMessage::CloseHierarchyContextMenu);
        }
        Task::none()
    }

    fn system_appearance_event(&mut self, appearance: SystemAppearance) -> Task<Message> {
        if self.appearance_mode != AppearanceMode::System {
            return Task::none();
        }
        self.last_appearance_generation = self.last_appearance_generation.saturating_add(1);
        let generation = self.last_appearance_generation;
        let appearance = resolved_system_appearance(appearance);
        let callbacks = Arc::clone(&self.callbacks);
        Task::perform(
            Self::run_blocking_operation("apply system appearance", move || {
                callbacks.system_appearance_changed(appearance)
            }),
            move |result| Message::SystemAppearanceChangedFinished { generation, result },
        )
    }

    fn apply_appearance(&mut self, appearance: ResolvedAppearance) {
        self.appearance = appearance;
        let theme = ParchMintTheme::new(appearance).editor_theme();
        for native in self.windows.values_mut() {
            if let NativeWindow::Project(state) = native {
                for binding in state.editor_bindings.values_mut() {
                    binding.set_theme(theme);
                }
            }
        }
    }

    /// Builds the launcher surface with owned display values. Keeping this
    /// static makes it usable by the headless visual-verification boundary.
    fn launcher_view(&self, window: window::Id) -> Element<'static, Message> {
        launcher_surface(
            self.launcher.recent_projects(),
            self.launcher.new_project(),
            self.creating_project,
            self.opening_project,
            self.status.as_deref().map(str::to_owned),
            self.callbacks.github_available().then_some(window),
        )
    }

    #[cfg(feature = "visual-verification")]
    pub(crate) fn verification_launcher_element() -> Element<'static, ()> {
        let mut launcher = LauncherState::default();
        launcher.add_recent_project("Northbound", "/Projects/Northbound", "4 days ago · 9:07 AM");
        launcher.add_recent_project(
            "The Glass Harbor",
            "/Projects/Glass-Harbor",
            "yesterday · 4:18 PM",
        );
        launcher_surface(
            launcher.recent_projects(),
            launcher.new_project(),
            false,
            false,
            None,
            Some(window::Id::unique()),
        )
        .map(|_| ())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the native window owns the independently scoped view inputs"
    )]
    fn typed_project_view<'a>(
        id: window::Id,
        workspace: &'a ProjectWorkspace,
        editor_hosts: &'a EditorHostSlots,
        spelling_menu: Option<&'a SpellingMenu>,
        destination: RibbonDestination,
        layout: &'a ShellLayout,
        inspector_expansion: [bool; 3],
        appearance: ResolvedAppearance,
        close_failure: Option<&str>,
        notifications: &'a [WorkspaceNotification],
        notification_drawer_open: bool,
        github_status: Option<&'static str>,
    ) -> Element<'a, Message> {
        let theme = ParchMintTheme::new(appearance);
        // Other destinations do not mount the editor. Building both panes here
        // still projects their documents on every Overview scroll event.
        let editor: Element<'a, ProjectSurfaceMessage> = if matches!(
            destination,
            RibbonDestination::Editor | RibbonDestination::GlobalSearch
        ) {
            let breadcrumbs = workspace.active_editor_breadcrumbs();
            let content_width = (destination == RibbonDestination::Editor).then(|| {
                if workspace.editor().expanded_pane().is_some() {
                    layout.ribbon().width() as f32
                } else {
                    crate::iced_project_surface::editor_measure_width(layout) as f32
                }
            });
            crate::iced_editor_surface::editor_center_surface_with_breadcrumbs_at_width(
                workspace.editor(),
                theme,
                editor_hosts,
                spelling_menu,
                &breadcrumbs,
                workspace.hierarchy_drag_source().is_some(),
                content_width,
            )
            .map(ProjectSurfaceMessage::EditorCenter)
        } else {
            Space::new().into()
        };
        let surface = workspace_surface(
            workspace,
            destination,
            theme,
            editor,
            layout,
            inspector_expansion,
            github_status,
        )
        .map(move |message| Message::ProjectSurface {
            window: id,
            message,
        });
        let toast_visible = notifications
            .last()
            .is_some_and(|entry| entry.expires_at.is_some());
        let toast: Element<'a, Message> = notifications
            .last()
            .filter(|entry| entry.expires_at.is_some())
            .map_or_else(
                || Space::new().into(),
                |notification| {
                    let heading = match notification.kind {
                        NotificationKind::Information => "ParchMint",
                        NotificationKind::Error => "Error",
                    };
                    let interaction = if notification.kind == NotificationKind::Error {
                        Interaction::Error
                    } else {
                        Interaction::Rest
                    };
                    container(
                        row![
                            column![
                                text(heading).size(12),
                                crate::scroll_gate::smooth(
                                    iced::widget::scrollable(
                                        text(notification.message.clone()).size(13)
                                    )
                                    .height(Length::Shrink),
                                ),
                            ]
                            .spacing(2)
                            .width(Length::Fill),
                            button(crate::icons::icon_sized(crate::icons::Icon::Close, 16))
                                .on_press(Message::DismissNotification {
                                    window: id,
                                    notification_id: notification.id,
                                }),
                        ]
                        .spacing(8),
                    )
                    .padding([8, 12])
                    .width(Length::Fill)
                    .max_width(360)
                    .max_height(100)
                    .style(move |_| {
                        components::surface(theme, components::Surface::Elevated, interaction)
                    })
                    .into()
                },
            );
        let drawer: Element<'a, Message> = if notification_drawer_open {
            let entries = notifications.iter().rev().take(12).fold(
                column![].spacing(8),
                |column, notification| {
                    let kind = match notification.kind {
                        NotificationKind::Information => "Info",
                        NotificationKind::Error => "Error",
                    };
                    column.push(
                        row![
                            column![
                                text(kind).size(11),
                                text(notification.message.clone())
                                    .size(12)
                                    .width(Length::Fill),
                            ]
                            .spacing(2)
                            .width(Length::Fill),
                            button(
                                text(
                                    if notification
                                        .action_key
                                        .as_deref()
                                        .is_some_and(|key| key.starts_with("draft-transfer:"))
                                    {
                                        "Discard unsaved draft text"
                                    } else {
                                        "Dismiss"
                                    }
                                )
                                .size(11)
                            )
                            .on_press(Message::DismissNotification {
                                window: id,
                                notification_id: notification.id,
                            }),
                        ]
                        .align_y(iced::alignment::Vertical::Top),
                    )
                },
            );
            container(
                column![
                    row![
                        text("Notifications").size(14),
                        Space::new().width(Length::Fill),
                        button(text("Clear").size(12))
                            .on_press(Message::ClearNotifications { window: id }),
                    ]
                    .align_y(iced::alignment::Vertical::Center),
                    crate::scroll_gate::smooth(
                        iced::widget::scrollable(entries).height(Length::Shrink),
                    ),
                    button(text("Close").size(12))
                        .on_press(Message::ToggleNotificationDrawer { window: id }),
                ]
                .spacing(10),
            )
            .padding(12)
            .width(360)
            .max_height(320)
            .style(move |_| {
                components::surface(theme, components::Surface::Elevated, Interaction::Rest)
            })
            .into()
        } else {
            Space::new().into()
        };
        let drawer = if notification_drawer_open {
            crate::motion::enter("notifications", drawer)
        } else {
            drawer
        };
        let drawer = container(drawer)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(iced::Padding {
                top: 0.0,
                right: 12.0,
                bottom: 36.0,
                left: 0.0,
            })
            .align_x(iced::alignment::Horizontal::Right)
            .align_y(iced::alignment::Vertical::Bottom);
        let notification_button: Element<'a, Message> = if notifications.is_empty() {
            Space::new().into()
        } else {
            container(
                button(text("Notifications").size(11))
                    .padding([3, 6])
                    .on_press(Message::ToggleNotificationDrawer { window: id })
                    .style(move |_, status| {
                        components::button_style(
                            theme,
                            ButtonKind::Quiet,
                            components::button_interaction(status, false),
                        )
                    }),
            )
            .width(Length::Fill)
            .align_x(iced::alignment::Horizontal::Right)
            .into()
        };

        let notices = container(
            column![
                crate::motion::reveal(toast_visible && !notification_drawer_open, toast),
                notification_button,
            ]
            .spacing(6)
            .width(360),
        )
        .padding(iced::Padding {
            top: 12.0,
            right: 12.0,
            bottom: 36.0,
            left: 12.0,
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Right)
        .align_y(iced::alignment::Vertical::Bottom);
        let content: Element<'a, Message> = stack![surface, notices, drawer]
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        let modal: Option<Element<'a, Message>> = if close_failure.is_some() {
            Some(Self::native_error_modal(
                "Couldn't save before closing",
                "Your project is still open. Exiting without saving discards changes that have not been saved.",
                row![
                    button(components::button_label("Keep working"))
                        .on_press(Message::CancelClose(id)),
                    button(components::button_label("Exit without saving"))
                        .on_press(Message::ExitWithoutSaving(id)),
                    button(components::button_label("Try again")).on_press(Message::RetryClose(id)),
                ]
                .spacing(8)
                .into(),
                theme,
            ))
        } else {
            None
        };
        match modal {
            Some(modal) => stack![
                content,
                opaque(
                    container(crate::motion::enter("native dialog", modal))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(iced::alignment::Horizontal::Center)
                        .align_y(iced::alignment::Vertical::Center)
                        .style(move |_| components::scrim(theme))
                )
            ]
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
            None => content,
        }
    }

    fn native_error_modal<'a>(
        title: &'a str,
        detail: &'a str,
        actions: Element<'a, Message>,
        theme: ParchMintTheme,
    ) -> Element<'a, Message> {
        container(
            column![
                text(title).size(18),
                text(detail).size(13),
                row![Space::new().width(Length::Fill), actions].spacing(10),
            ]
            .spacing(8),
        )
        .padding(16)
        .width(Length::Fixed(440.0))
        .style(move |_| {
            components::surface(
                theme,
                crate::components::Surface::Dialog,
                Interaction::Error,
            )
        })
        .into()
    }

    fn update_project_surface(
        &mut self,
        id: window::Id,
        message: ProjectSurfaceMessage,
    ) -> Task<Message> {
        self.update_project_surface_with_origin(id, message, false)
    }

    fn update_project_surface_with_origin(
        &mut self,
        id: window::Id,
        message: ProjectSurfaceMessage,
        draft_initialization: bool,
    ) -> Task<Message> {
        if self.github_blocks_project_input(id) {
            return Task::none();
        }
        if matches!(message, ProjectSurfaceMessage::ManageGitHub) {
            return self.update_github(id, github_workflow::Action::Manage);
        }
        if let ProjectSurfaceMessage::ViewHistoryOriginals(checkpoint) = &message {
            return parchmint_domain::decode_stable_id(checkpoint).map_or_else(
                Task::none,
                |bytes| {
                    self.update_github(
                        id,
                        github_workflow::Action::ViewOriginals(
                            parchmint_history_api::CheckpointId::from_bytes(bytes),
                        ),
                    )
                },
            );
        }
        if matches!(
            &message,
            ProjectSurfaceMessage::Project(ProjectMessage::DisconnectChatGptPlan)
        ) {
            let Some(expected) = self.windows.get(&id).and_then(|window| match window {
                NativeWindow::Project(state) => state
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.assistant_settings().saved_profile.clone()),
                _ => None,
            }) else {
                return Task::none();
            };
            if let Err(error) = self.callbacks.begin_chatgpt_disconnect(expected) {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.assistant_settings_mut().error = Some(error);
                }
                return Task::none();
            }
            for window_state in self.windows.values_mut() {
                if let NativeWindow::Project(state) = window_state
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.assistant_settings_mut().plan_requests_blocked = true;
                    workspace.cancel_chatgpt_sign_in();
                    workspace.cancel_assistant_requests();
                    if let Err(error) = Self::queue_assistant_conversation(state)
                        && let Some(workspace) = state.workspace.as_mut()
                    {
                        workspace.set_assistant_history_error(Some(error));
                    }
                }
            }
        }
        if self.closing_windows.contains(&id)
            && matches!(
                &message,
                ProjectSurfaceMessage::Project(
                    ProjectMessage::ConnectChatGptPlan
                        | ProjectMessage::RetryChatGptPlan
                        | ProjectMessage::BeginChatGptAccountConnection(_)
                        | ProjectMessage::BeginChatGptPlanConnection
                        | ProjectMessage::RestoreAssistantRequest { .. }
                        | ProjectMessage::AskWithDocumentNotes
                        | ProjectMessage::SelectAssistantTab(_)
                        | ProjectMessage::SetAssistantDraft { .. }
                        | ProjectMessage::EditAssistantDraft { .. }
                        | ProjectMessage::UndoAssistantDraft { .. }
                        | ProjectMessage::NewAssistantConversation(_)
                        | ProjectMessage::SelectAssistantConversation { .. }
                        | ProjectMessage::CommitAssistantConversationRename { .. }
                        | ProjectMessage::ConfirmAssistantConversationDelete { .. }
                        | ProjectMessage::SubmitAssistant { .. }
                        | ProjectMessage::CancelAssistant { .. }
                        | ProjectMessage::ConfirmClearAssistant
                        | ProjectMessage::RetryAssistantHistory
                        | ProjectMessage::ToggleAssistantContextRule { .. }
                        | ProjectMessage::SetAssistantContextScope { .. }
                        | ProjectMessage::SetAssistantSelectionOnly { .. }
                        | ProjectMessage::SetAssistantNotes { .. }
                        | ProjectMessage::BeginResearchImport { .. }
                        | ProjectMessage::BeginManualResearchImport
                        | ProjectMessage::SetResearchSourceUrl(_)
                        | ProjectMessage::SetResearchImportTitle(_)
                        | ProjectMessage::EditResearchImportBody(_)
                        | ProjectMessage::SetResearchImportDestination(_)
                        | ProjectMessage::SetResearchImportForm(_)
                        | ProjectMessage::SelectResearchOriginal(_)
                        | ProjectMessage::ResumeResearchImport
                        | ProjectMessage::CancelResearchImport
                        | ProjectMessage::ConfirmResearchImport
                )
            )
        {
            return Task::none();
        }
        if matches!(self.windows.get(&id), Some(NativeWindow::Project(state)) if state.history_restore_is_busy())
        {
            return Task::none();
        }
        if let ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
            crate::EditorMessage::SelectComment(thread),
        )) = &message
        {
            let node = self.windows.get(&id).and_then(|window| {
                let NativeWindow::Project(state) = window else {
                    return None;
                };
                let workspace = state.workspace.as_ref()?;
                let document = workspace.editor().comment_thread(thread)?.document_id();
                if workspace
                    .editor()
                    .pane(workspace.editor().focused_pane())
                    .active_document()
                    == Some(document)
                {
                    return None;
                }
                workspace
                    .explorer()
                    .rows()
                    .into_iter()
                    .find(|row| row.document_id == Some(document))
                    .map(|row| row.id.to_owned())
                    .or_else(|| workspace.node_for_document(document))
            });
            if let Some(node) = node {
                return self
                    .update_project_surface(
                        id,
                        ProjectSurfaceMessage::Project(ProjectMessage::OpenHierarchyNode(node)),
                    )
                    .chain(Task::done(Message::ProjectSurface {
                        window: id,
                        message,
                    }));
            }
        }
        if matches!(message, ProjectSurfaceMessage::ShowProjectChooser) {
            self.project_chooser = Some(id);
            self.creating_project = false;
            self.status = None;
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                async move { callbacks.recent_projects() },
                Message::RecentProjectsRefreshed,
            );
        }
        if matches!(message, ProjectSurfaceMessage::Navigate(_)) {
            self.project_chooser = None;
            if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
                && let Some(workspace) = state.workspace.as_mut()
            {
                workspace.cancel_chatgpt_sign_in();
                workspace.shortcut_settings_mut().shortcut_recording = None;
            }
        }
        match &message {
            ProjectSurfaceMessage::Project(ProjectMessage::ClearShortcut(command)) => {
                let mut bindings = self.keybindings.clone();
                bindings.insert(command.clone(), None);
                return self.save_keybindings(id, bindings);
            }
            ProjectSurfaceMessage::Project(ProjectMessage::ResetShortcut(command)) => {
                let mut bindings = self.keybindings.clone();
                bindings.remove(command);
                return self.save_keybindings(id, bindings);
            }
            ProjectSurfaceMessage::Project(ProjectMessage::ResetAllShortcuts) => {
                return self.save_keybindings(id, Default::default());
            }
            _ => {}
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::SetUiZoom(value)) = message {
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                Self::run_blocking_operation("set interface zoom", move || {
                    callbacks.set_ui_zoom(value)
                }),
                move |result| Message::ZoomFinished { value, result },
            );
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::SetAppearance(mode)) = message {
            // The selection follows the saved application preference, not an
            // optimistic per-window value that could outlive a failed write.
            return self.update_inner(Message::AppearanceSelected(mode));
        }
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id) else {
            return Task::none();
        };
        if !draft_initialization
            && matches!(
                &message,
                ProjectSurfaceMessage::ReturnToWriting
                    | ProjectSurfaceMessage::Project(ProjectMessage::OpenAssistantPassage(_))
                    | ProjectSurfaceMessage::Project(ProjectMessage::OpenHierarchyNode(_))
                    | ProjectSurfaceMessage::Project(ProjectMessage::ActivateCard(_))
                    | ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::NewTab(_))
                    | ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Scratch { .. })
                    | ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                        crate::EditorMessage::ActivateTab { .. }
                            | crate::EditorMessage::CloseTab { .. }
                    ))
                    | ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Mounted {
                        message: parchmint_editor_iced::MountedEditorMessage::Focus(_)
                            | parchmint_editor_iced::MountedEditorMessage::SetSelection(_)
                            | parchmint_editor_iced::MountedEditorMessage::Scroll { .. }
                            | parchmint_editor_iced::MountedEditorMessage::KeyCommand(_)
                            | parchmint_editor_iced::MountedEditorMessage::InsertText(_)
                            | parchmint_editor_iced::MountedEditorMessage::Clipboard(_)
                            | parchmint_editor_iced::MountedEditorMessage::ToggleInlineMark(_)
                            | parchmint_editor_iced::MountedEditorMessage::SetLink(_)
                            | parchmint_editor_iced::MountedEditorMessage::ToggleBlockFormat(_)
                            | parchmint_editor_iced::MountedEditorMessage::InsertAtomicBlock(_)
                            | parchmint_editor_iced::MountedEditorMessage::ApplyParagraphStyle(_),
                        ..
                    })
                    | ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                        crate::EditorMessage::Format(_)
                            | crate::EditorMessage::Undo
                            | crate::EditorMessage::Redo
                            | crate::EditorMessage::ApplyLink
                            | crate::EditorMessage::RemoveLink
                            | crate::EditorMessage::NavigateFind(_)
                    ))
            )
        {
            state.assistant_interaction_generation =
                state.assistant_interaction_generation.saturating_add(1);
            state.pending_assistant_navigation = None;
        }
        let assistant_interaction_generation = state.assistant_interaction_generation;
        if matches!(
            &message,
            ProjectSurfaceMessage::Project(
                ProjectMessage::OpenAssistantPassage(_) | ProjectMessage::SelectAssistantTab(_)
            )
        ) {
            Self::sync_live_editor_revisions(state);
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::OpenAssistantPassage(source)) =
            &message
            && state.workspace.as_ref().is_some_and(|workspace| {
                workspace.assistant_return().is_none()
                    && workspace.assistant_source_is_current(source)
                    && workspace.node_for_document(&source.document_id).is_some()
            })
            && let Some(location) = Self::capture_assistant_return(state)
            && let Some(workspace) = state.workspace.as_mut()
        {
            workspace.remember_assistant_return(location);
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::OpenAssistantPassage(source)) =
            &message
            && let Some(workspace) = state.workspace.as_ref()
            && workspace.assistant_source_is_current(source)
            && let Some(draft) = workspace
                .editor()
                .pane(EditorPane::Primary)
                .active_document()
            && workspace.editor().scratch_is_pending(draft)
        {
            state.pending_assistant_navigation = Some(PendingAssistantNavigation {
                source: source.clone(),
                draft: draft.to_owned(),
                interaction_generation: assistant_interaction_generation,
            });
            return Task::none();
        }
        if matches!(message, ProjectSurfaceMessage::ReturnToWriting) {
            return Self::return_to_writing_task(id, state, assistant_interaction_generation);
        }
        if let ProjectSurfaceMessage::OpenAssistantSource(url) = &message {
            return Self::link_action_task(id, state, url.clone(), false);
        }
        if let ProjectSurfaceMessage::SaveResearchOriginal(source_id) = &message {
            let Some(ports) = state.project.ports().cloned() else {
                return Task::none();
            };
            let source_id = *source_id;
            let capability = state.project.window;
            let session = state.project.session;
            return Task::perform(
                async move {
                    let selected = {
                        let access = ports.access().map_err(|error| error.to_string())?;
                        let selected = access
                            .platform_services()
                            .map_err(|error| error.to_string())?
                            .dialogs
                            .choose_path(
                                capability,
                                PathDialog {
                                    kind: PathDialogKind::SaveFile,
                                    title: Some("Save original research source".into()),
                                },
                            )
                            .await
                            .map_err(|error| error.to_string())?;
                        if selected.window() != capability {
                            return Err(
                                "The save dialog is no longer available for this project.".into()
                            );
                        }
                        selected.into_value()
                    };
                    let Some(destination) = selected else {
                        return Ok(false);
                    };
                    let (sender, receiver) = iced::futures::channel::oneshot::channel();
                    worker_pool::submit(move || {
                        let result = (|| {
                            let access = ports.access().map_err(|error| error.to_string())?;
                            access
                                .workflows(|workflows| {
                                    workflows.save_research_original(source_id, destination)
                                })
                                .map_err(|error| error.to_string())?
                                .map_err(|error| error.to_string())
                        })();
                        let _ = sender.send(result);
                    })?;
                    receiver
                        .await
                        .map_err(|_| "The save worker stopped.".to_owned())??;
                    Ok(true)
                },
                move |result| Message::ResearchOriginalSaved {
                    window: id,
                    capability,
                    session,
                    result,
                },
            );
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::SubmitAssistant {
            tab,
            conversation_id,
        }) = &message
        {
            if state.workspace.as_ref().is_some_and(|workspace| {
                workspace.assistant_tab() == *tab
                    && workspace
                        .assistant_thread(*tab)
                        .is_some_and(|thread| thread.id == *conversation_id)
            }) {
                return Self::assistant_request_task(id, state);
            }
            return Task::none();
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::ProposeCheckEdit {
            conversation_id,
            turn,
            finding,
            evidence,
        }) = &message
        {
            return Self::assistant_edit_proposal_task(
                id,
                state,
                conversation_id,
                *turn,
                *finding,
                *evidence,
            );
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::ApplyResearchEdit {
            conversation_id,
            turn,
        }) = &message
        {
            return Self::apply_research_edit(id, state, conversation_id, *turn);
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::ApplyCheckEdit { conversation_id }) =
            &message
        {
            return Self::apply_assistant_edit(id, state, conversation_id);
        }
        if matches!(
            message,
            ProjectSurfaceMessage::Project(ProjectMessage::RetryAssistantHistory)
        ) {
            let error = Self::queue_assistant_conversation(state).err();
            if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                workspace.set_assistant_history_error(Some(error));
            }
            return Task::none();
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::CancelAssistant {
            tab,
            conversation_id,
        }) = &message
        {
            if let Some(workspace) = state.workspace.as_mut()
                && let Some(thread) = workspace.assistant_thread_by_id_mut(*tab, conversation_id)
                && let Some(pending) = thread.pending.take()
            {
                pending
                    .cancelled
                    .store(true, std::sync::atomic::Ordering::Release);
                thread.progress = Default::default();
                if pending.edit_origin.is_none() {
                    thread.remember_interrupted(pending.prompt, pending.mode);
                }
                thread.error =
                    Some("Request stopped. The provider may still charge for it.".into());
            }
            let error = Self::queue_assistant_conversation(state).err();
            if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                workspace.set_assistant_history_error(Some(error));
            }
            return Task::none();
        }
        if let ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::AttachAssistantSelection(
            pane,
        )) = &message
        {
            let captured = Self::capture_assistant_selection(state, *pane);
            if let Some(workspace) = state.workspace.as_mut() {
                let tab = match workspace.assistant_tab() {
                    crate::AssistantDockTab::Research => crate::AssistantDockTab::Research,
                    _ => crate::AssistantDockTab::Ask,
                };
                workspace.update(ProjectMessage::SelectAssistantTab(tab));
                let thread = workspace.assistant_thread_mut(tab);
                thread.list_open = false;
                match captured {
                    Some(selected) => {
                        thread.selection_attachment = Some(selected);
                        thread.selection_only = false;
                        thread.error = None;
                    }
                    None => {
                        thread.error =
                            Some("Select a passage in the editor before attaching it.".into())
                    }
                }
            }
            state.shell.layout_mut().set_inspector_visible(true);
            return Self::focus_assistant_input(state, crate::HarnessTarget::AssistantDraft.id());
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::DraftResearchNote {
            conversation_id,
        }) = &message
        {
            if let Some(workspace) = state.workspace.as_mut()
                && workspace.assistant_tab() == crate::AssistantDockTab::Research
            {
                let thread = workspace.assistant_thread_mut(crate::AssistantDockTab::Research);
                if &thread.id == conversation_id
                    && thread.pending.is_none()
                    && thread.draft.trim().is_empty()
                    && !thread.turns.is_empty()
                {
                    thread.draft = "Turn our discussion so far into a concise research note with a useful title. Preserve agreed facts and decisions, distinguish open questions, and include sources.".into();
                    thread.draft_editor =
                        iced::widget::text_editor::Content::with_text(&thread.draft);
                    return Self::assistant_request_task(id, state);
                }
            }
            return Task::none();
        }
        let Some(workspace) = state.workspace.as_mut() else {
            return Task::none();
        };

        if matches!(
            message,
            ProjectSurfaceMessage::Project(ProjectMessage::ConfirmClearAssistant)
        ) {
            workspace.update(ProjectMessage::ConfirmClearAssistant);
            workspace.mark_assistant_history_touched();
            let error = Self::queue_assistant_conversation(state).err();
            if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                workspace.set_assistant_history_error(Some(error));
            }
            return Task::none();
        }

        if let ProjectSurfaceMessage::Project(
            message @ (ProjectMessage::BeginAssistantReference
            | ProjectMessage::AttachAssistantReference(_)),
        ) = &message
        {
            workspace.update(message.clone());
            workspace.mark_assistant_history_touched();
            let error = Self::queue_assistant_conversation(state).err();
            if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                workspace.set_assistant_history_error(Some(error));
            }
            return Self::focus_assistant_input(state, crate::HarnessTarget::AssistantDraft.id());
        }

        if matches!(
            &message,
            ProjectSurfaceMessage::Project(ProjectMessage::ConfirmResearchImport)
        ) && workspace.assistant_tab() != crate::AssistantDockTab::Research
        {
            return Task::none();
        }
        if let ProjectSurfaceMessage::Project(
            message @ (ProjectMessage::ToggleAssistantConversationList(_)
            | ProjectMessage::SelectAssistantConversation { .. }
            | ProjectMessage::NewAssistantConversation(_)),
        ) = &message
        {
            let persistent = !matches!(message, ProjectMessage::ToggleAssistantConversationList(_));
            workspace.update(message.clone());
            let list_open = workspace
                .assistant_thread(workspace.assistant_tab())
                .is_some_and(|thread| thread.list_open);
            if persistent {
                workspace.mark_assistant_history_touched();
                let error = Self::queue_assistant_conversation(state).err();
                if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                    workspace.set_assistant_history_error(Some(error));
                }
            }
            return Self::focus_assistant_input(
                state,
                if list_open {
                    crate::HarnessTarget::AssistantConversationSearch.id()
                } else {
                    crate::HarnessTarget::AssistantDraft.id()
                },
            );
        }
        if let ProjectSurfaceMessage::Project(
            message @ (ProjectMessage::BeginAssistantConversationRenameById(_)
            | ProjectMessage::BeginAssistantConversationRename(_)),
        ) = &message
        {
            workspace.update(message.clone());
            return Self::focus_assistant_input(
                state,
                crate::HarnessTarget::AssistantConversationName.id(),
            );
        }

        if let ProjectSurfaceMessage::Project(ProjectMessage::SetAssistantDraft {
            tab,
            conversation_id,
            value,
        }) = &message
        {
            workspace.update(ProjectMessage::SetAssistantDraft {
                tab: *tab,
                conversation_id: conversation_id.clone(),
                value: value.clone(),
            });
            workspace.mark_assistant_history_touched();
            state.assistant_history_debounce.schedule(Instant::now());
            return Task::none();
        }

        if let ProjectSurfaceMessage::Project(ProjectMessage::EditAssistantDraft {
            tab,
            conversation_id,
            action,
        }) = &message
        {
            let edited = action.is_edit();
            workspace.update(ProjectMessage::EditAssistantDraft {
                tab: *tab,
                conversation_id: conversation_id.clone(),
                action: action.clone(),
            });
            if edited {
                workspace.mark_assistant_history_touched();
                state.assistant_history_debounce.schedule(Instant::now());
            }
            return Task::none();
        }

        if let ProjectSurfaceMessage::Project(
            message @ ProjectMessage::BrowseAssistantPrompt { .. },
        ) = &message
        {
            workspace.update(message.clone());
            workspace.mark_assistant_history_touched();
            let error = Self::queue_assistant_conversation(state).err();
            if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                workspace.set_assistant_history_error(Some(error));
            }
            return Task::none();
        }

        if let ProjectSurfaceMessage::Project(ProjectMessage::UndoAssistantDraft {
            tab,
            conversation_id,
            redo,
        }) = &message
        {
            workspace.update(ProjectMessage::UndoAssistantDraft {
                tab: *tab,
                conversation_id: conversation_id.clone(),
                redo: *redo,
            });
            workspace.mark_assistant_history_touched();
            let error = Self::queue_assistant_conversation(state).err();
            if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                workspace.set_assistant_history_error(Some(error));
            }
            return Task::none();
        }

        if let Some((settings_mode, refresh)) = match &message {
            ProjectSurfaceMessage::Project(ProjectMessage::SetAssistantModelPickerOpen(true)) => {
                Some((false, false))
            }
            ProjectSurfaceMessage::Project(
                ProjectMessage::SetAssistantSettingsModelPickerOpen(true),
            ) => Some((true, false)),
            ProjectSurfaceMessage::Project(ProjectMessage::RefreshAssistantModels {
                settings_mode,
            }) => Some((*settings_mode, true)),
            _ => None,
        } {
            let settings = workspace.assistant_settings_mut();
            let Some((generation, profile)) =
                settings.begin_model_catalog(settings_mode, refresh, Instant::now())
            else {
                return Task::none();
            };
            let mut request_profile = profile.clone();
            // Model discovery does not send the configured model. Allow a
            // empty model setting to recover through the picker while
            // retaining the actual draft as the stale-result identity.
            if request_profile.model.trim().is_empty() {
                request_profile.model = "model-discovery".into();
            }
            let session = state.project.session;
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                Self::run_blocking_operation("list AI models", move || {
                    callbacks.assistant_models(request_profile)
                }),
                move |result| Message::AssistantModelsFinished {
                    window: id,
                    session,
                    generation,
                    profile,
                    result,
                },
            );
        }
        if let ProjectSurfaceMessage::Project(ProjectMessage::ChooseAssistantModel(model)) =
            &message
        {
            let settings = workspace.assistant_settings_mut();
            let current_profile = &settings.saved_profile;
            if settings.busy || current_profile.model == *model {
                return Task::none();
            }
            if settings.models_profile.as_ref() != Some(current_profile)
                || !settings.models.contains(model)
            {
                settings.models_error =
                    Some("Provider settings changed. Reopen the model picker.".into());
                return Task::none();
            }
            settings.busy = true;
            settings.models_error = None;
            let profile = settings.saved_profile.clone();
            let expected = profile.clone();
            let model = model.clone();
            let session = state.project.session;
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                Self::run_blocking_operation("select AI model", move || {
                    callbacks.choose_assistant_model(profile, model)
                }),
                move |result| Message::AssistantModelSelected {
                    window: id,
                    session,
                    expected,
                    result,
                },
            );
        }

        if matches!(
            &message,
            ProjectSurfaceMessage::Project(
                ProjectMessage::ConnectChatGptPlan
                    | ProjectMessage::DisconnectChatGptPlan
                    | ProjectMessage::RetryChatGptPlan
            )
        ) {
            let settings = workspace.assistant_settings_mut();
            let retry = matches!(
                &message,
                ProjectSurfaceMessage::Project(ProjectMessage::RetryChatGptPlan)
            );
            let connect = matches!(
                &message,
                ProjectSurfaceMessage::Project(ProjectMessage::ConnectChatGptPlan)
            );
            if (settings.busy && (connect || retry || settings.plan_cancel.is_none()))
                || (connect && !settings.confirm_chatgpt)
            {
                return Task::none();
            }
            settings.confirm_chatgpt = false;
            settings.busy = true;
            settings.error = None;
            let expected = settings.saved_profile.clone();
            let account_key = settings.pending_plan_account.clone();
            let edit_generation = settings.edit_generation;
            let session = state.project.session;
            let capability = state.project.window;
            let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            settings.plan_cancel = Some(cancelled.clone());
            let request_cancelled = cancelled.clone();
            let completion_expected = expected.clone();
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                Self::run_blocking_operation("connect ChatGPT plan", move || {
                    let result = if connect {
                        callbacks.connect_chatgpt_plan(
                            capability,
                            expected,
                            account_key,
                            request_cancelled,
                        )
                    } else if retry {
                        callbacks.retry_chatgpt_plan(expected)
                    } else {
                        callbacks.disconnect_chatgpt_plan(expected)
                    };
                    let profile = callbacks.assistant_preferences();
                    Ok((result, profile))
                }),
                move |outcome| {
                    let (result, profile) = match outcome {
                        Ok((result, profile)) => (result, Some(profile)),
                        Err(error) => (Err(error), None),
                    };
                    Message::AssistantPlanFinished {
                        retry,
                        expected: completion_expected.clone(),
                        window: id,
                        session,
                        edit_generation,
                        cancelled: cancelled.clone(),
                        profile,
                        result: Box::new(result),
                    }
                },
            );
        }

        if matches!(
            message,
            ProjectSurfaceMessage::Project(
                ProjectMessage::SaveAssistantSettings | ProjectMessage::RemoveAssistantKey
            )
        ) {
            let settings = workspace.assistant_settings_mut();
            if settings.busy {
                return Task::none();
            }
            settings.busy = true;
            settings.error = None;
            let removing_key = matches!(
                message,
                ProjectSurfaceMessage::Project(ProjectMessage::RemoveAssistantKey)
            );
            let mut profile = if removing_key {
                settings.saved_profile.clone()
            } else {
                settings.profile.clone()
            };
            if !removing_key {
                if let Err(error) = profile.validate_system_prompts() {
                    settings.busy = false;
                    settings.error = Some(error);
                    return Task::none();
                }
                let values = crate::project_workspace::parse_dollars(&settings.budget_draft)
                    .zip(crate::project_workspace::parse_dollars(
                        &settings.warning_draft,
                    ))
                    .zip(settings.reset_draft.parse::<u8>().ok());
                let Some(((budget, warning), reset)) =
                    values.filter(|((budget, warning), reset)| {
                        *budget > 0 && warning <= budget && (1..=28).contains(reset)
                    })
                else {
                    settings.busy = false;
                    settings.error = Some(
                        "Enter a valid monthly limit, warning amount, and reset day from 1 to 28."
                            .into(),
                    );
                    return Task::none();
                };
                profile.monthly_budget_cents = budget;
                profile.warning_cents = warning;
                profile.reset_day = reset;
            }
            let key = if removing_key {
                Default::default()
            } else {
                settings.key.clone()
            };
            let session_only = settings.session_only;
            let edit_generation = settings.edit_generation;
            let session = state.project.session;
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                Self::run_blocking_operation("save AI assistant settings", move || {
                    callbacks.configure_assistant(profile, key, session_only, removing_key)
                }),
                move |result| Message::AssistantSettingsFinished {
                    window: id,
                    session,
                    edit_generation,
                    removing_key,
                    result,
                },
            );
        }

        if matches!(
            &message,
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                crate::EditorMessage::CloseTab { .. }
                    | crate::EditorMessage::MoveTabToOtherPane { .. }
                    | crate::EditorMessage::SelectComment(_)
                    | crate::EditorMessage::ToggleCommentResolved { .. }
                    | crate::EditorMessage::RequestDeleteCommentThread(_)
            ))
        ) {
            workspace.update(ProjectMessage::CloseHierarchyContextMenu);
        }
        let message = match message {
            ProjectSurfaceMessage::OpenAssistantSettings => {
                workspace.update(ProjectMessage::SelectSettingsCategory(
                    crate::SettingsCategory::AiAssistant,
                ));
                ProjectSurfaceMessage::Navigate(RibbonDestination::Settings)
            }
            ProjectSurfaceMessage::OpenDocumentHistory(document_id) => {
                if workspace
                    .explorer()
                    .node_id_for_document(&document_id)
                    .is_none()
                {
                    return Task::none();
                }
                workspace.update(ProjectMessage::CloseHierarchyContextMenu);
                workspace.update(ProjectMessage::SetHistoryDocumentFilter(Some(document_id)));
                ProjectSurfaceMessage::Navigate(RibbonDestination::History)
            }
            ProjectSurfaceMessage::Navigate(RibbonDestination::History) => {
                workspace.update(ProjectMessage::SetHistoryDocumentFilter(None));
                ProjectSurfaceMessage::Navigate(RibbonDestination::History)
            }
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::OpenDocumentContext {
                pane,
                document_id,
                point,
            }) => ProjectSurfaceMessage::Project(ProjectMessage::OpenTabContextMenu {
                pane,
                document_id,
                point,
            }),
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                crate::EditorMessage::Format(command),
            )) if workspace
                .editor()
                .pane(workspace.editor().focused_pane())
                .active_document()
                .is_some_and(|id| workspace.editor().scratch(id).is_some()) =>
            {
                let pane = workspace.editor().focused_pane();
                let id = workspace
                    .editor()
                    .pane(pane)
                    .active_document()
                    .expect("scratch tab")
                    .to_owned();
                ProjectSurfaceMessage::Project(ProjectMessage::FormatScratch { pane, id, command })
            }
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::ManageStyles) => {
                ProjectSurfaceMessage::Project(ProjectMessage::ManageSettings(
                    crate::SettingsCategory::Styles,
                ))
            }
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Scratch {
                pane,
                id,
                action,
            }) => ProjectSurfaceMessage::Project(ProjectMessage::EditScratch { pane, id, action }),
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::NewTab(pane)) => {
                ProjectSurfaceMessage::Project(ProjectMessage::NewDraft(pane))
            }
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                crate::EditorMessage::CloseTab {
                    pane,
                    ref document_id,
                },
            )) if workspace.begin_closing_draft(pane, document_id) => {
                if workspace.modal().is_some() {
                    state
                        .shell
                        .open_dialog(crate::DialogKind::RestoreConfirmation);
                    state.modal_focus = ModalFocus::Cancel;
                    return iced::widget::operation::focus(crate::focus::modal_cancel_id());
                }
                return Task::none();
            }
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                crate::EditorMessage::Save,
            )) if state.shell.destination() == RibbonDestination::Editor
                && workspace.begin_filing_active_draft() =>
            {
                state
                    .shell
                    .open_dialog(crate::DialogKind::RestoreConfirmation);
                state.modal_focus = ModalFocus::Draft(0);
                return Task::batch([
                    iced::widget::operation::focus(crate::HarnessTarget::DraftTitle.id()),
                    iced::widget::operation::select_all(crate::HarnessTarget::DraftTitle.id()),
                ]);
            }
            message => message,
        };

        if matches!(
            workspace.content_state(),
            crate::ContentState::Loading | crate::ContentState::Recovery
        ) && !matches!(
            &message,
            ProjectSurfaceMessage::Project(
                ProjectMessage::AcceptRecovery
                    | ProjectMessage::DiscardRecovery
                    | ProjectMessage::RetryRecovery
                    | ProjectMessage::ToggleRecoveryDetails
            )
        ) {
            return Task::none();
        }

        match message {
            ProjectSurfaceMessage::Navigate(destination) => {
                workspace.editor_mut().exit_pane_focus();
                if destination == RibbonDestination::Cards
                    && workspace.explorer().selected_ids().is_empty()
                {
                    workspace.reveal_focused_editor_document();
                }
                state.shell.select_destination(destination);
                if destination == RibbonDestination::History {
                    let ticket = workspace.begin_task(ProjectTask::LoadHistory);
                    if let Some(feeds) = state.service_feeds.as_ref() {
                        let document = workspace
                            .history()
                            .active_document_filter()
                            .and_then(|document| stable_id_bytes(document).ok())
                            .map(parchmint_domain::DocumentId::from_bytes);
                        let job = feeds.history_list(None, HISTORY_PAGE_SIZE, document);
                        let load = Task::perform(Self::run_service_job(job), move |result| {
                            Message::HistoryFinished {
                                window: id,
                                ticket,
                                append: false,
                                result,
                            }
                        });
                        let maintenance =
                            state
                                .project
                                .ports()
                                .cloned()
                                .map_or_else(Task::none, |ports| {
                                    Task::perform(
                                        Self::run_blocking_operation(
                                            "inspect History maintenance",
                                            move || {
                                                let access = ports
                                                    .access()
                                                    .map_err(|error| error.to_string())?;
                                                access
                                                    .history_maintenance(|history| history.status())
                                                    .map_err(|error| error.to_string())?
                                                    .map_err(|error| error.to_string())
                                            },
                                        ),
                                        move |result| Message::HistoryMaintenanceFinished {
                                            window: id,
                                            result,
                                        },
                                    )
                                });
                        return Task::batch([load, maintenance]);
                    }
                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                        ticket,
                        ProjectTaskPayload::Failed(
                            "History is unavailable for this project session.".to_owned(),
                        ),
                    ));
                }
                if destination == RibbonDestination::RecentlyDeleted
                    && let Some(ProjectEffect::PreviewDeleted {
                        node_id,
                        checkpoint_id,
                        document_id,
                    }) = workspace.selected_deleted_preview_effect()
                {
                    let ticket = workspace.begin_task(ProjectTask::PreviewDeleted {
                        node_id: node_id.clone(),
                        checkpoint_id: checkpoint_id.clone(),
                        document_id: document_id.clone(),
                    });
                    if let Some(feeds) = state.service_feeds.as_ref() {
                        let job = feeds.deleted_preview(node_id, checkpoint_id, document_id);
                        let preview = Task::perform(Self::run_service_job(job), move |result| {
                            Message::DeletedPreviewFinished {
                                window: id,
                                ticket,
                                result,
                            }
                        });
                        return preview;
                    }
                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                        ticket,
                        ProjectTaskPayload::Failed(
                            "Recently Deleted preview is unavailable for this project session."
                                .to_owned(),
                        ),
                    ));
                }
                if matches!(
                    destination,
                    RibbonDestination::Editor | RibbonDestination::GlobalSearch
                ) {
                    restore_search_scroll(workspace)
                } else {
                    Task::none()
                }
            }
            ProjectSurfaceMessage::ShowProjectChooser
            | ProjectSurfaceMessage::OpenAssistantSettings
            | ProjectSurfaceMessage::OpenAssistantSource(_)
            | ProjectSurfaceMessage::ReturnToWriting
            | ProjectSurfaceMessage::SaveResearchOriginal(_)
            | ProjectSurfaceMessage::ViewHistoryOriginals(_)
            | ProjectSurfaceMessage::ManageGitHub
            | ProjectSurfaceMessage::OpenDocumentHistory(_) => unreachable!(),
            ProjectSurfaceMessage::ToggleExplorer => {
                let visible = workspace.editor().expanded_pane().is_some()
                    || !state.shell.layout().explorer_is_visible();
                state.shell.layout_mut().set_explorer_visible(visible);
                workspace.editor_mut().exit_pane_focus();
                if visible {
                    restore_search_scroll(workspace)
                } else {
                    Task::none()
                }
            }
            ProjectSurfaceMessage::ToggleInspector => {
                let notes_selected = workspace.assistant_tab() == crate::AssistantDockTab::Notes;
                let visible = workspace.editor().expanded_pane().is_some()
                    || !state.shell.layout().inspector_is_visible()
                    || !notes_selected;
                if visible {
                    workspace.update(ProjectMessage::SelectAssistantTab(
                        crate::AssistantDockTab::Notes,
                    ));
                }
                state.shell.layout_mut().set_inspector_visible(visible);
                workspace.editor_mut().exit_pane_focus();
                Task::none()
            }

            ProjectSurfaceMessage::BeginResize(panel) => {
                state.resizing = Some(panel);
                Task::none()
            }
            ProjectSurfaceMessage::LoadMoreHistory => {
                let Some(cursor) = workspace.history().next_cursor().map(str::to_owned) else {
                    return Task::none();
                };
                workspace.begin_history_load_more();
                let ticket = workspace.begin_task(ProjectTask::LoadHistory);
                let Some(feeds) = state.service_feeds.as_ref() else {
                    workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                        ticket,
                        ProjectTaskPayload::Failed(
                            "History is unavailable for this project session.".to_owned(),
                        ),
                    ));
                    return Task::none();
                };
                let affected = workspace
                    .history()
                    .active_document_filter()
                    .and_then(|document| stable_id_bytes(document).ok())
                    .map(parchmint_domain::DocumentId::from_bytes);
                let job = feeds.history_list(
                    Some(HistoryCursor::new(cursor)),
                    HISTORY_PAGE_SIZE,
                    affected,
                );
                Task::perform(Self::run_service_job(job), move |result| {
                    Message::HistoryFinished {
                        window: id,
                        ticket,
                        append: true,
                        result,
                    }
                })
            }
            ProjectSurfaceMessage::HierarchyRenameShown(node_id) => {
                if state.pending_hierarchy_rename_focus.as_deref() != Some(node_id.as_str()) {
                    return Task::none();
                }
                state.pending_hierarchy_rename_focus = None;
                let input_id = crate::iced_project_surface::hierarchy_rename_input_id(&node_id);
                iced::widget::operation::focus(input_id.clone())
                    .chain(iced::widget::operation::select_all(input_id))
            }
            ProjectSurfaceMessage::MetadataFieldCreationShown => {
                if !state.pending_metadata_field_creation_focus {
                    return Task::none();
                }
                state.pending_metadata_field_creation_focus = false;
                iced::widget::operation::focus(
                    crate::iced_project_surface::metadata_field_name_input_id(),
                )
            }
            ProjectSurfaceMessage::Project(mut message) => {
                apply_hierarchy_pointer_modifiers(&mut message, state.modifiers);
                let restores_search_scroll = matches!(message, ProjectMessage::ShowGlobalSearch);
                let resets_search_scroll = matches!(
                    message,
                    ProjectMessage::SetGlobalSearchQuery(_)
                        | ProjectMessage::SetGlobalSearchOptions { .. }
                );
                let new_scratch_pane = match &message {
                    ProjectMessage::NewDraft(pane) => Some(*pane),
                    _ => None,
                };
                let outline_field_focus = match &message {
                    ProjectMessage::BeginOutlineField { field_id, .. } => {
                        Some(if field_id.is_none() {
                            crate::HarnessTarget::InspectorSynopsis.id()
                        } else {
                            iced::widget::Id::new("outline-metadata")
                        })
                    }
                    _ => None,
                };
                let outline_rename = matches!(message, ProjectMessage::CommitHierarchyRename)
                    && state.shell.destination() == RibbonDestination::Cards;
                let focus_outline_synopsis = outline_rename && workspace.renaming_created_item();
                if outline_rename {
                    message = ProjectMessage::CommitOutlineHierarchyRename;
                }
                let opened_document = match &message {
                    ProjectMessage::OpenAssistantPassage(source) => workspace
                        .assistant_source_is_current(source)
                        .then(|| source.document_id.clone()),
                    ProjectMessage::ActivateCard(node_id)
                    | ProjectMessage::OpenHierarchyNode(node_id)
                    | ProjectMessage::OpenHierarchyNodeInCompanion(node_id) => workspace
                        .explorer()
                        .row(node_id)
                        .and_then(|node| node.document_id)
                        .map(str::to_owned),
                    _ => None,
                };
                let focus_explorer = matches!(
                    &message,
                    ProjectMessage::SelectHierarchy { .. }
                        | ProjectMessage::ToggleHierarchyExpanded(_)
                        | ProjectMessage::SelectAndToggleHierarchyExpanded(_)
                        | ProjectMessage::NavigateExplorer(_)
                );
                if focus_explorer {
                    state.shell.focus(crate::FocusTarget::Explorer);
                }
                let filing_draft = matches!(
                    workspace.modal(),
                    Some(crate::ProjectModal::FileDraft { .. })
                );
                let modal_before_kind = workspace.modal().as_ref().map(std::mem::discriminant);
                let modal_before = modal_before_kind.is_some();
                let opens_hierarchy_context = matches!(
                    &message,
                    ProjectMessage::OpenHierarchyContextMenu { .. }
                        | ProjectMessage::OpenTabContextMenu { .. }
                        | ProjectMessage::OpenCommentContextMenu { .. }
                );
                let hierarchy_rename_target = match &message {
                    ProjectMessage::RequestCreateHierarchy { .. } => {
                        Some("pending-hierarchy-creation".into())
                    }
                    ProjectMessage::BeginHierarchyRename(node_id) => Some(node_id.clone()),
                    _ => None,
                };
                let begins_metadata_field_creation =
                    matches!(&message, ProjectMessage::CreateMetadataField);
                let reduced_motion = match &message {
                    ProjectMessage::SetReducedMotion(value) => Some(*value),
                    _ => None,
                };
                let history_filter = match &message {
                    ProjectMessage::SetHistoryDocumentFilter(document) => Some(document.clone()),
                    ProjectMessage::SetHistoryGroupFilter(_) => Some(None),
                    _ => None,
                };
                let clipboard_status = match &message {
                    ProjectMessage::CopySelection => Some("Project item copied"),
                    ProjectMessage::CutSelection => Some("Project item ready to move"),
                    ProjectMessage::CancelCut => Some("Project move cancelled"),
                    ProjectMessage::PasteSelection { .. } => Some("Pasting project item…"),
                    _ => None,
                };
                let defer_inspector_commit = matches!(
                    &message,
                    ProjectMessage::SetSynopsis { .. }
                        | ProjectMessage::EditMetadata { .. }
                        | ProjectMessage::SetMetadataValue { .. }
                        | ProjectMessage::UpdateMetadataField { .. }
                );
                if matches!(message, ProjectMessage::ShowGlobalSearch) {
                    state.shell.select_destination(RibbonDestination::Editor);
                    state.shell.layout_mut().set_explorer_visible(true);
                    state.shell.open_global_search();
                } else if matches!(message, ProjectMessage::ShowExplorer) {
                    state.shell.close_global_search();
                }

                let defer_research_draft = matches!(
                    &message,
                    ProjectMessage::SetResearchSourceUrl(_)
                        | ProjectMessage::SetResearchImportTitle(_)
                        | ProjectMessage::EditResearchImportBody(_)
                );
                let persist_research_draft = matches!(
                    &message,
                    ProjectMessage::BeginResearchImport { .. }
                        | ProjectMessage::RestoreAssistantRequest { .. }
                        | ProjectMessage::AskWithDocumentNotes
                        | ProjectMessage::SelectAssistantTab(_)
                        | ProjectMessage::NewAssistantConversation(_)
                        | ProjectMessage::SelectAssistantConversation { .. }
                        | ProjectMessage::CommitAssistantConversationRename { .. }
                        | ProjectMessage::ConfirmAssistantConversationDelete { .. }
                        | ProjectMessage::BeginManualResearchImport
                        | ProjectMessage::SetResearchSourceUrl(_)
                        | ProjectMessage::SetResearchImportTitle(_)
                        | ProjectMessage::EditResearchImportBody(_)
                        | ProjectMessage::SetResearchImportDestination(_)
                        | ProjectMessage::SetResearchImportForm(_)
                        | ProjectMessage::SelectResearchOriginal(_)
                        | ProjectMessage::ResumeResearchImport
                        | ProjectMessage::CancelResearchImport
                        | ProjectMessage::ConfirmResearchImport
                        | ProjectMessage::ToggleAssistantContextRule { .. }
                        | ProjectMessage::SetAssistantContextScope { .. }
                        | ProjectMessage::SetAssistantSelectionOnly { .. }
                ) && !matches!(&message, ProjectMessage::EditResearchImportBody(action) if !action.is_edit());
                let focus_assistant_draft = match &message {
                    ProjectMessage::ClearAssistantSelectionAttachment => true,
                    ProjectMessage::ToggleAssistantContextRule {
                        tab,
                        conversation_id,
                        ..
                    }
                    | ProjectMessage::SetAssistantContextScope {
                        tab,
                        conversation_id,
                        ..
                    }
                    | ProjectMessage::SetAssistantSelectionOnly {
                        tab,
                        conversation_id,
                        ..
                    } => {
                        workspace.assistant_tab() != crate::AssistantDockTab::Notes
                            && workspace
                                .assistant_thread(*tab)
                                .is_some_and(|thread| &thread.id == conversation_id)
                    }
                    _ => false,
                };
                let previous_section = workspace.cards().section_id().to_owned();
                let mut effects = workspace.update(message);
                for effect in &mut effects {
                    if let ProjectEffect::NavigateAssistantPassage {
                        interaction_generation,
                        ..
                    } = effect
                    {
                        *interaction_generation = assistant_interaction_generation;
                    }
                }
                if persist_research_draft {
                    workspace.mark_assistant_history_touched();
                    if defer_research_draft {
                        state.assistant_history_debounce.schedule(Instant::now());
                    } else {
                        let queued = state.assistant_history_debounce.flush(|| {
                            let snapshot = workspace.assistant_conversation_snapshot();
                            state
                                .project
                                .ports()
                                .map(|ports| {
                                    let access =
                                        ports.access().map_err(|error| error.to_string())?;
                                    access
                                        .assistant(|assistant| {
                                            assistant
                                                .map(|service| service.queue_conversation(snapshot))
                                        })
                                        .map_err(|error| error.to_string())?
                                        .transpose()
                                })
                                .unwrap_or(Ok(None))
                        });
                        match queued {
                            Ok(Some(())) => workspace.set_assistant_history_check_pending(true),
                            Ok(None) => {}
                            Err(error) => {
                                workspace.set_assistant_history_error(Some(error));
                                if let Some(nonce) =
                                    effects.iter().find_map(|effect| match effect {
                                        ProjectEffect::ImportResearch { nonce, .. } => Some(*nonce),
                                        _ => None,
                                    })
                                {
                                    workspace.complete_research_import(nonce, false);
                                    return Task::none();
                                }
                            }
                        }
                    }
                }
                let cards_section_changed = workspace.cards().section_id() != previous_section;
                if let Some(document_id) = opened_document {
                    state.shell.select_destination(RibbonDestination::Editor);
                    state
                        .shell
                        .focus(crate::FocusTarget::EditorDocument(document_id));
                }
                if let Some(document_id) = effects.iter().find_map(|effect| match effect {
                    ProjectEffect::OpenDocumentInPrimary(document_id)
                    | ProjectEffect::OpenDocumentInCompanion(document_id) => {
                        Some(document_id.clone())
                    }
                    _ => None,
                }) {
                    state
                        .shell
                        .focus(crate::FocusTarget::EditorDocument(document_id));
                }
                if begins_metadata_field_creation {
                    state.pending_metadata_field_creation_focus = true;
                }
                if opens_hierarchy_context {
                    state.suppress_next_context_menu_dismissal = true;
                }
                let modal_after_kind = workspace.modal().as_ref().map(std::mem::discriminant);
                let modal_after = modal_after_kind.is_some();
                let focus_draft_title = !filing_draft
                    && matches!(
                        workspace.modal(),
                        Some(crate::ProjectModal::FileDraft { .. })
                    );
                let focus_modal_initial = modal_after && modal_before_kind != modal_after_kind;
                if focus_modal_initial {
                    state
                        .shell
                        .open_dialog(crate::DialogKind::RestoreConfirmation);
                    state.modal_focus = ModalFocus::Cancel;
                } else if modal_before && !modal_after {
                    state.shell.dismiss_dialog();
                    if state.shell.destination() == RibbonDestination::Editor
                        && let Some(binding) = state
                            .editor_bindings
                            .get(&workspace.editor().focused_pane())
                    {
                        let _ = binding.restore_focus();
                    }
                }
                if let Some(status) = clipboard_status {
                    self.status = Some(DesktopStatus::Info(status.to_owned()));
                }
                if let Some(value) = reduced_motion {
                    let callbacks = Arc::clone(&self.callbacks);
                    return Task::perform(
                        Self::run_blocking_operation("set motion", move || {
                            callbacks.set_reduced_motion(value)
                        }),
                        move |result| Message::MotionFinished { value, result },
                    );
                }
                let keep_explorer_focus =
                    focus_explorer && state.shell.focus_target() == crate::FocusTarget::Explorer;
                let mut direct = Vec::new();
                let mut retry_project = false;
                let mut tasks = Vec::new();
                if focus_assistant_draft {
                    state.shell.focus(crate::FocusTarget::Inspector);
                    for binding in state.editor_bindings.values() {
                        let _ = binding.host().blur();
                    }
                    tasks.push(iced::widget::operation::focus(
                        crate::HarnessTarget::AssistantDraft.id(),
                    ));
                }
                if let Some(pane) = new_scratch_pane {
                    state.shell.select_destination(RibbonDestination::Editor);
                    if let Some(document) = workspace.editor().pane(pane).active_document() {
                        state
                            .shell
                            .focus(crate::FocusTarget::EditorDocument(document.to_owned()));
                        tasks.push(iced::widget::operation::focus(iced::widget::Id::from(
                            format!("scratch-editor-{document}"),
                        )));
                    }
                }
                if cards_section_changed {
                    tasks.push(iced::widget::operation::snap_to(
                        crate::HarnessTarget::CardsList.id(),
                        iced::widget::scrollable::RelativeOffset::START,
                    ));
                }
                if resets_search_scroll {
                    tasks.push(iced::widget::operation::snap_to(
                        crate::HarnessTarget::GlobalSearchResults.id(),
                        iced::widget::scrollable::RelativeOffset::START,
                    ));
                } else if restores_search_scroll {
                    tasks.push(restore_search_scroll(workspace));
                    state.shell.focus(crate::FocusTarget::None);
                    for binding in state.editor_bindings.values() {
                        let _ = binding.host().blur();
                    }
                    tasks.push(iced::widget::operation::focus(
                        crate::iced_project_surface::global_search_query_input_id(),
                    ));
                }
                if keep_explorer_focus {
                    for binding in state.editor_bindings.values() {
                        if let Err(error) =
                            binding.update(parchmint_editor_iced::MountedEditorMessage::Blur)
                        {
                            self.status = Some(DesktopStatus::Error(error.to_string()));
                        }
                    }
                    tasks.push(iced::widget::operation::focus(
                        crate::focus::region_id(crate::F6Region::Explorer)
                            .expect("Explorer has a stable F6 region"),
                    ));
                }
                if filing_draft && !modal_after {
                    if let Some(binding) = state
                        .editor_bindings
                        .get(&workspace.editor().focused_pane())
                        && let Err(error) = binding.restore_focus()
                    {
                        self.status = Some(DesktopStatus::Error(error.to_string()));
                    }
                    tasks.push(iced::widget::operation::focus(
                        crate::focus::region_id(crate::F6Region::FocusedEditor)
                            .expect("editor focus region"),
                    ));
                }
                if focus_draft_title {
                    state.modal_focus = ModalFocus::Draft(0);
                    tasks.push(
                        iced::widget::operation::focus(crate::HarnessTarget::DraftTitle.id())
                            .chain(iced::widget::operation::select_all(
                                crate::HarnessTarget::DraftTitle.id(),
                            )),
                    );
                }
                if focus_modal_initial && !focus_draft_title {
                    tasks.push(iced::widget::operation::focus(
                        crate::focus::modal_cancel_id(),
                    ));
                }
                if let Some(node_id) = hierarchy_rename_target {
                    state.shell.focus(crate::FocusTarget::None);
                    for binding in state.editor_bindings.values() {
                        if let Err(error) = binding.host().blur() {
                            self.status = Some(DesktopStatus::Error(error.to_string()));
                        }
                    }
                    if state.shell.destination() == RibbonDestination::Cards {
                        tasks.push(reveal_outline_card(
                            workspace,
                            state.shell.layout(),
                            &node_id,
                        ));
                    } else {
                        state.shell.layout_mut().set_explorer_visible(true);
                    }
                    state.pending_hierarchy_rename_focus = Some(node_id.clone());
                    let input_id = crate::iced_project_surface::hierarchy_rename_input_id(&node_id);
                    tasks.push(
                        crate::focus::reveal_text_input(
                            crate::iced_project_surface::explorer_scroll_id(),
                            input_id.clone(),
                        )
                        .chain(iced::widget::operation::focus(input_id.clone()))
                        .chain(iced::widget::operation::select_all(input_id)),
                    );
                }
                if let Some(id) = outline_field_focus {
                    tasks.push(iced::widget::operation::focus(id));
                }
                if focus_outline_synopsis {
                    state.shell.focus(crate::FocusTarget::None);
                    if let Some(node_id) = workspace.inspector_node_id().map(str::to_owned) {
                        tasks.push(reveal_outline_card(
                            workspace,
                            state.shell.layout(),
                            &node_id,
                        ));
                    }
                    tasks.push(iced::widget::operation::focus(
                        crate::HarnessTarget::InspectorSynopsis.id(),
                    ));
                }
                if begins_metadata_field_creation {
                    tasks.push(iced::widget::operation::focus(
                        crate::iced_project_surface::metadata_field_name_input_id(),
                    ));
                }
                if let Some(document) = history_filter {
                    let ticket = workspace.begin_task(ProjectTask::LoadHistory);
                    if let Some(feeds) = state.service_feeds.as_ref() {
                        let affected = document
                            .as_deref()
                            .and_then(|document| stable_id_bytes(document).ok())
                            .map(parchmint_domain::DocumentId::from_bytes);
                        let job = feeds.history_list(None, HISTORY_PAGE_SIZE, affected);
                        tasks.push(Task::perform(Self::run_service_job(job), move |result| {
                            Message::HistoryFinished {
                                window: id,
                                ticket,
                                append: false,
                                result,
                            }
                        }));
                    } else {
                        workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                            ticket,
                            ProjectTaskPayload::Failed(
                                "History is unavailable for this project session.".to_owned(),
                            ),
                        ));
                    }
                }
                for effect in effects {
                    match effect {
                        effect @ (ProjectEffect::CommitNodeTitle { .. }
                        | ProjectEffect::CommitSynopsis { .. }
                        | ProjectEffect::CommitMetadataValue { .. }
                        | ProjectEffect::UpsertMetadataField(_))
                            if defer_inspector_commit =>
                        {
                            state
                                .deferred_inspector_commits
                                .schedule(effect, Instant::now());
                        }
                        ProjectEffect::ChooseExportDestination => {
                            let Some(ports) = state.project.ports().cloned() else {
                                workspace.update(ProjectMessage::ExportFailed(
                                    "Export destination chooser is unavailable.".to_owned(),
                                ));
                                continue;
                            };
                            let capability = state.project.window;
                            tasks.push(Task::perform(
                                async move {
                                    let access =
                                        ports.access().map_err(|error| error.to_string())?;
                                    let selected = access
                                        .platform_services()
                                        .map_err(|error| error.to_string())?
                                        .dialogs
                                        .choose_path(
                                            capability,
                                            PathDialog {
                                                kind: PathDialogKind::SaveFile,
                                                title: Some("Export manuscript".to_owned()),
                                            },
                                        )
                                        .await
                                        .map_err(|error| error.to_string())?;
                                    if selected.window() != capability {
                                        return Err(
                                            "export dialog returned for a stale window".to_owned()
                                        );
                                    }
                                    Ok(selected.into_value())
                                },
                                move |result| Message::ExportDestinationChosen {
                                    window: id,
                                    result,
                                },
                            ));
                        }
                        ProjectEffect::ReinitializeHistory => {
                            let Some(ports) = state.project.ports().cloned() else {
                                workspace.fail_history_workflow(
                                    "History maintenance is unavailable for this session."
                                        .to_owned(),
                                );
                                continue;
                            };
                            let mutation = state
                                .opaque_mutations
                                .begin(OpaqueMutationKind::HistoryReinitialize);
                            let launch = move |_: &NativeProjectState| {
                                let ports = ports.clone();
                                Task::perform(
                                    Self::run_blocking_operation(
                                        "reinitialize History",
                                        move || {
                                            let access = ports
                                                .access()
                                                .map_err(|error| error.to_string())?;
                                            access
                                                .history_maintenance(|history| {
                                                    history.reinitialize()
                                                })
                                                .map_err(|error| error.to_string())?
                                                .map_err(|error| error.to_string())
                                        },
                                    ),
                                    move |result| Message::HistoryReinitialized {
                                        window: id,
                                        mutation: Some(mutation),
                                        result,
                                    },
                                )
                            };
                            let prior_projects = state.project_mutations.queued.len();
                            state
                                .opaque_mutations
                                .enqueue(mutation, prior_projects, launch);
                        }
                        ProjectEffect::SearchProject {
                            query,
                            case_sensitive,
                            whole_word,
                            generation,
                        } => {
                            let request = SearchRequest {
                                text: query,
                                case_sensitive,
                                whole_word,
                                generation,
                                metadata_fields: state
                                    .project
                                    .project_ui
                                    .as_ref()
                                    .map(|project| {
                                        project
                                            .snapshot
                                            .project
                                            .metadata
                                            .iter()
                                            .map(|field| field.id)
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                            };
                            if state.autosave.dirty_sessions.is_empty()
                                && !state.autosave.save_in_flight
                            {
                                tasks.push(Self::start_global_search(
                                    id,
                                    workspace,
                                    state.service_feeds.as_ref(),
                                    request,
                                ));
                                continue;
                            }

                            state.pending_global_search = Some(request);
                            if state.autosave.save_in_flight
                                || state.autosave.recovery_projection_in_flight
                                || state.project_mutations.blocks_close()
                                || state.opaque_mutations.blocks_close()
                            {
                                self.status = Some(DesktopStatus::Info(
                                    "Saving the latest draft before searching…".into(),
                                ));
                                continue;
                            }
                            let Some(ports) = state.project.ports().cloned() else {
                                Self::fail_pending_global_search(
                                    workspace,
                                    &mut state.pending_global_search,
                                    "Project search cannot save this draft because persistence is unavailable."
                                        .into(),
                                );
                                continue;
                            };
                            let Some(adapter) = state.project.editor_adapter().cloned() else {
                                Self::fail_pending_global_search(
                                    workspace,
                                    &mut state.pending_global_search,
                                    "Project search cannot read the latest draft because the editor is unavailable."
                                        .into(),
                                );
                                continue;
                            };
                            let plans = match editor_projection_plans(
                                adapter.as_ref(),
                                deduplicated_editor_sessions(
                                    state
                                        .editor_bindings
                                        .values()
                                        .map(MountedEditorBinding::session),
                                    state.retained_editor_sessions.values().cloned(),
                                ),
                                &state.autosave.projected_sessions,
                            ) {
                                Ok(plans) => plans,
                                Err(error) => {
                                    Self::fail_pending_global_search(
                                        workspace,
                                        &mut state.pending_global_search,
                                        error,
                                    );
                                    continue;
                                }
                            };
                            let ticket = AutosaveTicket {
                                dirty_sessions: state.autosave.dirty_sessions.clone(),
                            };
                            state.autosave.save_in_flight = true;
                            workspace
                                .update(ProjectMessage::StartSave(workspace.project_revision()));
                            tasks.push(Self::autosave_task(
                                id,
                                ports,
                                adapter,
                                plans,
                                ticket,
                                ProjectSaveKind::Autosave,
                            ));
                            self.status = Some(DesktopStatus::Info(
                                "Saving the latest draft before searching…".into(),
                            ));
                        }
                        ProjectEffect::PreviewHistory(checkpoint_id) => {
                            if let Some(feeds) = state.service_feeds.as_ref() {
                                let ticket = workspace.begin_task(ProjectTask::PreviewHistory {
                                    checkpoint_id: checkpoint_id.clone(),
                                });
                                let drafts = state
                                    .project
                                    .editor_adapter()
                                    .map(|adapter| {
                                        deduplicated_editor_sessions(
                                            state
                                                .editor_bindings
                                                .values()
                                                .map(MountedEditorBinding::session),
                                            state.retained_editor_sessions.values().cloned(),
                                        )
                                        .into_iter()
                                        .map(|session| {
                                            let revision = adapter.revision(session.clone())?;
                                            iced::futures::executor::block_on(
                                                adapter.project(session, revision),
                                            )
                                        })
                                        .collect::<Result<Vec<_>, _>>()
                                    })
                                    .transpose();
                                let drafts = match drafts {
                                    Ok(drafts) => drafts.unwrap_or_default(),
                                    Err(error) => {
                                        workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                            ticket, ProjectTaskPayload::Failed(format!("Could not read the current draft for History: {error}")),
                                        ));
                                        continue;
                                    }
                                };
                                let job = match workspace.history().active_document_filter() {
                                    Some(document_id) => feeds.history_document_preview(
                                        checkpoint_id,
                                        document_id.to_owned(),
                                        drafts,
                                    ),
                                    None => {
                                        feeds.history_project_preview(checkpoint_id, None, drafts)
                                    }
                                };
                                tasks.push(Task::perform(
                                    Self::run_service_job(job),
                                    move |result| Message::HistoryPreviewFinished {
                                        window: id,
                                        ticket,
                                        result,
                                    },
                                ));
                            } else {
                                let ticket = workspace
                                    .begin_task(ProjectTask::PreviewHistory { checkpoint_id });
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(
                                        "History preview is unavailable for this project session."
                                            .to_owned(),
                                    ),
                                ));
                            }
                        }
                        ProjectEffect::PreviewDeleted {
                            node_id,
                            checkpoint_id,
                            document_id,
                        } => {
                            if let Some(feeds) = state.service_feeds.as_ref() {
                                let ticket = workspace.begin_task(ProjectTask::PreviewDeleted {
                                    node_id: node_id.clone(),
                                    checkpoint_id: checkpoint_id.clone(),
                                    document_id: document_id.clone(),
                                });
                                let job =
                                    feeds.deleted_preview(node_id, checkpoint_id, document_id);
                                tasks.push(Task::perform(
                                    Self::run_service_job(job),
                                    move |result| Message::DeletedPreviewFinished {
                                        window: id,
                                        ticket,
                                        result,
                                    },
                                ));
                            } else {
                                let ticket = workspace.begin_task(ProjectTask::PreviewDeleted {
                                    node_id,
                                    checkpoint_id,
                                    document_id,
                                });
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(
                                        "Recently Deleted preview is unavailable for this project session."
                                            .to_owned(),
                                    ),
                                ));
                            }
                        }
                        ProjectEffect::FocusRecoveredEditor => {
                            if let (Some(feeds), Some(acceptance)) = (
                                state.service_feeds.as_ref(),
                                state.recovery_acceptance.take(),
                            ) {
                                let session = state.project.session;
                                let ticket = workspace.begin_task(ProjectTask::AcceptRecovery);
                                let feeds = feeds.clone();
                                let mutation = state
                                    .opaque_mutations
                                    .begin(OpaqueMutationKind::RecoveryAccept);
                                let launch = move |_: &NativeProjectState| {
                                    let job = feeds.accept_recovery(acceptance);
                                    let ticket = ticket.clone();
                                    Task::perform(Self::run_service_job(job), move |result| {
                                        Message::RecoveryAccepted {
                                            window: id,
                                            session,
                                            ticket,
                                            mutation: Some(mutation),
                                            result,
                                        }
                                    })
                                };
                                let prior_projects = state.project_mutations.queued.len();
                                state
                                    .opaque_mutations
                                    .enqueue(mutation, prior_projects, launch);
                            } else {
                                let ticket = workspace.begin_task(ProjectTask::AcceptRecovery);
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(
                                        "Recovery must be reconciled again before it can be accepted."
                                            .to_owned(),
                                    ),
                                ));
                            }
                        }
                        ProjectEffect::DiscardRecovery => {
                            if let (Some(feeds), Some(acceptance)) = (
                                state.service_feeds.as_ref(),
                                state.recovery_acceptance.take(),
                            ) {
                                let session = state.project.session;
                                let ticket = workspace.begin_task(ProjectTask::DiscardRecovery);
                                let feeds = feeds.clone();
                                let mutation = state
                                    .opaque_mutations
                                    .begin(OpaqueMutationKind::RecoveryDiscard);
                                let launch = move |_: &NativeProjectState| {
                                    let job = feeds.discard_recovery(acceptance);
                                    let ticket = ticket.clone();
                                    Task::perform(Self::run_service_job(job), move |result| {
                                        Message::RecoveryDiscarded {
                                            window: id,
                                            session,
                                            ticket,
                                            mutation: Some(mutation),
                                            result,
                                        }
                                    })
                                };
                                let prior_projects = state.project_mutations.queued.len();
                                state
                                    .opaque_mutations
                                    .enqueue(mutation, prior_projects, launch);
                            } else {
                                let ticket = workspace.begin_task(ProjectTask::DiscardRecovery);
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(
                                        "Recovery discard is unavailable for this project session."
                                            .to_owned(),
                                    ),
                                ));
                            }
                        }
                        ProjectEffect::ReconcileRecovery => {
                            if let Some(feeds) = state.service_feeds.as_ref() {
                                let session = state.project.session;
                                let ticket = workspace.begin_task(ProjectTask::ReconcileRecovery);
                                let job = feeds.reconcile_recovery();
                                tasks.push(Task::perform(
                                    Self::run_service_job(job),
                                    move |result| Message::RecoveryReconciled {
                                        window: id,
                                        session,
                                        ticket,
                                        result,
                                    },
                                ));
                            } else {
                                let ticket = workspace.begin_task(ProjectTask::ReconcileRecovery);
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(
                                        "Recovery reconciliation is unavailable for this project session."
                                            .to_owned(),
                                    ),
                                ));
                            }
                        }
                        ProjectEffect::BuildReplacementPreview {
                            captured_project_revision,
                            replacement,
                            ..
                        } => {
                            let Some(project_ui) = state.project.project_ui.as_ref() else {
                                self.status = Some(DesktopStatus::Error(
                                    "project snapshot is unavailable".into(),
                                ));
                                continue;
                            };
                            let ticket = workspace.begin_task(ProjectTask::ReplacementPreview);
                            if project_ui.snapshot.project.revision.value()
                                != captured_project_revision
                            {
                                let error =
                                    "project changed before replacement preview revalidation"
                                        .to_owned();
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(error.clone()),
                                ));
                                self.status = Some(DesktopStatus::Error(error));
                                continue;
                            }
                            let preview_results = workspace.replacement_preview().results();
                            let selection = replacement_selection(
                                &project_ui.snapshot,
                                &preview_results,
                                &workspace
                                    .replacement_preview()
                                    .included_match_ids()
                                    .into_iter()
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>(),
                                &replacement,
                            );
                            let ports = project_ui.ports.clone();
                            tasks.push(Task::perform(
                                async move {
                                    let selection = selection?;
                                    let access =
                                        ports.access().map_err(|error| error.to_string())?;
                                    access
                                        .replacements_service()
                                        .map_err(|error| error.to_string())?
                                        .preview(selection)
                                        .await
                                        .map(|_| ())
                                        .map_err(|error| error.to_string())
                                },
                                move |result| Message::ReplacementPreviewFinished {
                                    window: id,
                                    ticket,
                                    result,
                                },
                            ));
                        }
                        ProjectEffect::ApplyGlobalReplacement {
                            captured_project_revision,
                            included_match_ids,
                            replacement,
                        } => {
                            let Some(project_ui) = state.project.project_ui.as_ref() else {
                                self.status = Some(DesktopStatus::Error(
                                    "project snapshot is unavailable".into(),
                                ));
                                continue;
                            };
                            let ticket = workspace.begin_task(ProjectTask::ApplyReplacement);
                            if project_ui.snapshot.project.revision.value()
                                != captured_project_revision
                            {
                                let error =
                                    "project changed before replacement revalidation".to_owned();
                                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                    ticket,
                                    ProjectTaskPayload::Failed(error.clone()),
                                ));
                                self.status = Some(DesktopStatus::Error(error));
                                continue;
                            }
                            let mutation = state
                                .opaque_mutations
                                .begin(OpaqueMutationKind::Replacement);
                            let launch = move |state: &NativeProjectState| {
                                let ticket = ticket.clone();
                                let setup = (|| {
                                    let project_ui =
                                        state.project.project_ui.as_ref().ok_or_else(|| {
                                            "project snapshot is unavailable".to_owned()
                                        })?;
                                    let workspace = state.workspace.as_ref().ok_or_else(|| {
                                        "project workspace is unavailable".to_owned()
                                    })?;
                                    let selection = replacement_selection(
                                        &project_ui.snapshot,
                                        &workspace.replacement_preview().results(),
                                        &included_match_ids,
                                        &replacement,
                                    )?;
                                    Ok::<_, String>((project_ui.ports.clone(), selection))
                                })();
                                Task::perform(
                                    async move {
                                        let (ports, selection) = setup?;
                                        let access =
                                            ports.access().map_err(|error| error.to_string())?;
                                        access
                                            .replacements_service()
                                            .map_err(|error| error.to_string())?
                                            .apply(selection)
                                            .await
                                            .map_err(|error| error.to_string())?;
                                        access
                                            .snapshot(|query| query.snapshot())
                                            .map_err(|error| error.to_string())?
                                            .map_err(|error| error.to_string())
                                    },
                                    move |result| Message::ReplacementApplyFinished {
                                        window: id,
                                        ticket,
                                        mutation,
                                        result: Box::new(result),
                                    },
                                )
                            };
                            let prior_projects = state.project_mutations.queued.len();
                            state
                                .opaque_mutations
                                .enqueue(mutation, prior_projects, launch);
                        }
                        ProjectEffect::ExportEntireManuscript {
                            number_documents,
                            source_revision,
                        } => {
                            let Some(ports) = state.project.ports().cloned() else {
                                let error =
                                    "Project export is unavailable for this session.".to_owned();
                                workspace.update(ProjectMessage::ExportFailed(error.clone()));
                                self.status = Some(DesktopStatus::Error(error));
                                continue;
                            };
                            let ticket =
                                workspace.begin_task(ProjectTask::Export { source_revision });
                            let options = ExportRunOptions {
                                numbering: if number_documents {
                                    ExportNumbering::Documents
                                } else {
                                    ExportNumbering::None
                                },
                            };
                            let Some(selection) = state.export_destination.clone() else {
                                workspace.update(ProjectMessage::ExportFailed(
                                    "Select an export destination before running Export."
                                        .to_owned(),
                                ));
                                continue;
                            };
                            if state.autosave.dirty_sessions.is_empty()
                                && !state.autosave.save_in_flight
                            {
                                tasks
                                    .push(Self::export_task(id, ticket, ports, selection, options));
                                continue;
                            }

                            state.pending_export = Some(PendingExport {
                                ticket,
                                ports: ports.clone(),
                                selection,
                                options,
                            });
                            if state.autosave.save_in_flight
                                || state.autosave.recovery_projection_in_flight
                                || state.project_mutations.blocks_close()
                                || state.opaque_mutations.blocks_close()
                            {
                                self.status = Some(DesktopStatus::Info(
                                    "Saving the latest draft before exporting…".into(),
                                ));
                                continue;
                            }
                            let Some(adapter) = state.project.editor_adapter().cloned() else {
                                Self::fail_pending_export(
                                    workspace,
                                    &mut state.pending_export,
                                    "Export cannot read the latest draft because the editor is unavailable."
                                        .to_owned(),
                                );
                                continue;
                            };
                            let plans = match editor_projection_plans(
                                adapter.as_ref(),
                                deduplicated_editor_sessions(
                                    state
                                        .editor_bindings
                                        .values()
                                        .map(MountedEditorBinding::session),
                                    state.retained_editor_sessions.values().cloned(),
                                ),
                                &state.autosave.projected_sessions,
                            ) {
                                Ok(plans) => plans,
                                Err(error) => {
                                    Self::fail_pending_export(
                                        workspace,
                                        &mut state.pending_export,
                                        error,
                                    );
                                    continue;
                                }
                            };
                            let ticket = AutosaveTicket {
                                dirty_sessions: state.autosave.dirty_sessions.clone(),
                            };
                            state.autosave.save_in_flight = true;
                            workspace
                                .update(ProjectMessage::StartSave(workspace.project_revision()));
                            tasks.push(Self::autosave_task(
                                id,
                                ports,
                                adapter,
                                plans,
                                ticket,
                                ProjectSaveKind::Autosave,
                            ));
                            self.status = Some(DesktopStatus::Info(
                                "Saving the latest draft before exporting…".into(),
                            ));
                        }
                        ProjectEffect::CancelExport => {
                            let Some(operation) = state.active_export else {
                                self.status = Some(DesktopStatus::Error(
                                    "export operation is no longer active".into(),
                                ));
                                continue;
                            };
                            let Some(ports) = state.project.ports().cloned() else {
                                self.status = Some(DesktopStatus::Error(
                                    "project export port is unavailable".into(),
                                ));
                                continue;
                            };
                            tasks.push(Task::perform(
                                Self::run_blocking_operation("cancel export", move || {
                                    let access =
                                        ports.access().map_err(|error| error.to_string())?;
                                    access
                                        .export_target(|export| export.cancel_export(operation))
                                        .map_err(|error| error.to_string())?
                                        .map_err(|error| error.to_string())
                                }),
                                move |result| Message::ExportCancelFinished {
                                    window: id,
                                    operation,
                                    result,
                                },
                            ));
                        }
                        ProjectEffect::OpenExportResult(artifact) => {
                            let action = ExportArtifactAction::Open;
                            let Some(ports) = state.project.ports().cloned() else {
                                self.status = Some(DesktopStatus::Error(
                                    "project export port is unavailable".into(),
                                ));
                                continue;
                            };
                            tasks.push(Task::perform(
                                Self::run_blocking_operation("open export artifact", move || {
                                    let access =
                                        ports.access().map_err(|error| error.to_string())?;
                                    access
                                        .export_target(|export| {
                                            export.act_on_artifact(artifact, action)
                                        })
                                        .map_err(|error| error.to_string())?
                                        .map_err(|error| error.to_string())
                                }),
                                Message::ExportArtifactActionFinished,
                            ));
                        }
                        ProjectEffect::RevealExportResult(artifact) => {
                            let action = ExportArtifactAction::Reveal;
                            let Some(ports) = state.project.ports().cloned() else {
                                self.status = Some(DesktopStatus::Error(
                                    "project export port is unavailable".into(),
                                ));
                                continue;
                            };
                            tasks.push(Task::perform(
                                Self::run_blocking_operation("open export artifact", move || {
                                    let access =
                                        ports.access().map_err(|error| error.to_string())?;
                                    access
                                        .export_target(|export| {
                                            export.act_on_artifact(artifact, action)
                                        })
                                        .map_err(|error| error.to_string())?
                                        .map_err(|error| error.to_string())
                                }),
                                Message::ExportArtifactActionFinished,
                            ));
                        }
                        effect if project_effect_requires_durability(&effect) => {
                            let history_action = match &effect {
                                ProjectEffect::CreateNamedSnapshot(_) => {
                                    Some(HistoryWorkflowAction::NamedSnapshot)
                                }
                                ProjectEffect::RestoreHistory { .. } => {
                                    Some(HistoryWorkflowAction::Restore)
                                }
                                _ => None,
                            };
                            let ticket = ProjectMutationTicket {
                                effect,
                                history_action,
                                synopsis_commit: None,
                            };
                            if state.project_mutations.failed_effect.as_ref() == Some(&ticket)
                                || state.project_mutations.failed_save.as_ref() == Some(&ticket)
                            {
                                // Repeating the failed action is a retry. Adding
                                // another queued copy leaves it blocked forever
                                // behind the failure it was meant to recover from.
                                retry_project = true;
                            } else {
                                state.project_mutations.enqueue(ticket);
                            }
                        }
                        effect => direct.push(effect),
                    }
                }
                tasks.push(Self::project_effect_tasks(
                    id,
                    state.effect_executor.clone(),
                    direct,
                    state.workspace.as_deref(),
                ));
                tasks.push(if retry_project {
                    Self::retry_project_mutation(id, state)
                } else {
                    Self::launch_next_persistent_mutation(id, state)
                });
                Task::batch(tasks)
            }
            ProjectSurfaceMessage::EditorCenter(message) => {
                if let EditorCenterMessage::Workspace(
                    crate::EditorMessage::RequestDeleteCommentThread(thread_id),
                ) = &message
                {
                    // A sidebar context action needs a stable surface for confirmation.
                    workspace.update(ProjectMessage::OpenCommentDetails(thread_id.clone()));
                }
                if matches!(message, EditorCenterMessage::BeginComment) {
                    return match Self::begin_toolbar_comment(state) {
                        Ok(()) => {
                            iced::widget::operation::focus(crate::HarnessTarget::CommentDraft.id())
                        }
                        Err(error) => {
                            self.status = Some(DesktopStatus::Error(error));
                            Task::none()
                        }
                    };
                }
                if let EditorCenterMessage::Mounted {
                    pane,
                    view,
                    mount_generation,
                    ..
                } = &message
                {
                    let current = workspace.editor().pane(*pane);
                    if current.view() != *view
                        || current.mount_generation() != *mount_generation
                        || state.mounted_documents.get(pane).is_some_and(|document| {
                            !mount_matches_active_document(current.active_document(), *document)
                        })
                    {
                        return Task::none();
                    }
                }
                if let EditorCenterMessage::HierarchyDropTarget(pane) = message {
                    workspace.editor_mut().hover_tab_pane(pane);
                    workspace.update(ProjectMessage::SetDragDestination(Some(
                        DragDestination::EditorPane(pane),
                    )));
                    return Task::none();
                }
                if let EditorCenterMessage::ClearHierarchyDropTarget(pane) = message {
                    workspace.editor_mut().leave_tab_pane(pane);
                    workspace.update(ProjectMessage::ClearDragDestination(
                        DragDestination::EditorPane(pane),
                    ));
                    return Task::none();
                }
                let opens_find = message
                    .workspace_messages()
                    .iter()
                    .any(|message| matches!(message, crate::EditorMessage::OpenLocalFind));
                let begins_note_edit = message.workspace_messages().iter().any(|message| {
                    matches!(
                        message,
                        crate::EditorMessage::BeginEditCommentMessage { .. }
                            | crate::EditorMessage::BeginEditHoveredNote { .. }
                    )
                });
                // Mounted selection/focus messages focus the editor adapter.
                // Transfer Iced focus too, so a previously active text input
                // cannot keep receiving the same keystrokes.
                let restore_pane_focus = matches!(
                    &message,
                    EditorCenterMessage::Workspace(
                        crate::EditorMessage::TogglePaneFocus(_)
                            | crate::EditorMessage::ToggleCompanion
                    ) | EditorCenterMessage::Mounted {
                        message: parchmint_editor_iced::MountedEditorMessage::Focus(_)
                            | parchmint_editor_iced::MountedEditorMessage::SetSelection(_),
                        ..
                    }
                );
                let refresh_local_search = message.workspace_messages().iter().any(|message| {
                    matches!(
                        message,
                        crate::EditorMessage::SetFindQuery(_)
                            | crate::EditorMessage::SetFindOptions { .. }
                    )
                });
                let reveal_focused_document = message.workspace_messages().iter().any(|message| {
                    matches!(
                        message,
                        crate::EditorMessage::FocusPane(_)
                            | crate::EditorMessage::TogglePaneFocus(_)
                            | crate::EditorMessage::ToggleCompanion
                            | crate::EditorMessage::OpenTab { .. }
                            | crate::EditorMessage::OpenPreviewTab { .. }
                            | crate::EditorMessage::ActivateTab { .. }
                            | crate::EditorMessage::CloseTab { .. }
                    )
                });
                let reveal_selected_comment = message
                    .workspace_messages()
                    .iter()
                    .any(|message| matches!(message, crate::EditorMessage::SelectComment(_)));
                if let EditorCenterMessage::SetReplaceDraft { pane, value } = &message {
                    state.editor_hosts.set_replace_draft(*pane, value.clone());
                }

                let note_delete_before = workspace.editor().pending_delete_note().is_some();
                let mut effects = Vec::new();
                for workspace_message in message.workspace_messages() {
                    effects.extend(workspace.editor_mut().update(workspace_message));
                }
                workspace.prune_assistant_return();
                let note_delete_after = workspace.editor().pending_delete_note().is_some();
                if restore_pane_focus {
                    let editor = workspace.editor();
                    if let Some(document) = editor.pane(editor.focused_pane()).active_document() {
                        state
                            .shell
                            .focus(crate::FocusTarget::EditorDocument(document.to_owned()));
                    }
                }
                let mut pane_focus_task = if begins_note_edit {
                    iced::widget::operation::focus(crate::HarnessTarget::CommentEdit.id())
                } else if opens_find {
                    state.shell.focus(crate::FocusTarget::None);
                    for binding in state.editor_bindings.values() {
                        let _ = binding.host().blur();
                    }
                    iced::widget::operation::focus(
                        crate::HarnessTarget::LocalFind(workspace.editor().focused_pane()).id(),
                    )
                } else if restore_pane_focus {
                    crate::focus::region_id(crate::F6Region::FocusedEditor)
                        .map_or_else(Task::none, iced::widget::operation::focus)
                } else {
                    Task::none()
                };
                if !note_delete_before && note_delete_after {
                    if workspace.modal().is_none() {
                        state
                            .shell
                            .open_dialog(crate::DialogKind::RestoreConfirmation);
                    }
                    state.modal_focus = ModalFocus::Cancel;
                    pane_focus_task =
                        iced::widget::operation::focus(crate::focus::modal_cancel_id());
                } else if note_delete_before && !note_delete_after {
                    if workspace.modal().is_some() {
                        pane_focus_task =
                            iced::widget::operation::focus(crate::focus::modal_cancel_id());
                    } else {
                        state.shell.dismiss_dialog();
                    }
                }
                if reveal_focused_document {
                    workspace.reveal_focused_editor_document();
                    if let Some(document) = workspace
                        .editor()
                        .pane(workspace.editor().focused_pane())
                        .active_document()
                    {
                        state
                            .shell
                            .focus(crate::FocusTarget::EditorDocument(document.to_owned()));
                    }
                }
                if reveal_selected_comment {
                    state.shell.select_destination(RibbonDestination::Editor);
                    state.shell.layout_mut().set_inspector_visible(true);
                    state
                        .shell
                        .expand_inspector_section(crate::InspectorSection::Comments);
                }
                // An empty pane must stop rendering its mounted host in the
                // same update as the final tab close. Waiting for the
                // asynchronous effect executor leaves stale manuscript text
                // on screen for at least one frame (and indefinitely if that
                // task is superseded during shutdown).
                let mut immediate_effects = Vec::new();
                effects.retain(|effect| {
                    if let EditorEffect::UnmountView { pane, view } = effect {
                        immediate_effects.push((*pane, *view));
                        false
                    } else {
                        true
                    }
                });
                for (pane, view) in immediate_effects {
                    if let Some(binding) = state.editor_bindings.remove(&pane) {
                        if binding.view() == view {
                            if let Some(previous_document) = state.mounted_documents.remove(&pane) {
                                state
                                    .retained_editor_sessions
                                    .insert(previous_document, binding.session());
                            }
                            if let Err(error) = binding.detach() {
                                self.status = Some(DesktopStatus::Error(error.to_string()));
                            }
                        } else {
                            self.status = Some(DesktopStatus::Error(
                                "editor unmount view does not match the mounted pane".into(),
                            ));
                        }
                    }
                    state.mounted_documents.remove(&pane);
                    if pane == EditorPane::Primary {
                        state.editor_hosts.insert(
                            pane,
                            crate::iced_editor_surface::EditorPaneSlot::state(
                                crate::iced_editor_surface::EditorCenterPaneState::Empty,
                            ),
                        );
                    } else {
                        state.editor_hosts.remove(pane);
                    }
                }
                if refresh_local_search {
                    let pane = workspace.editor().focused_pane();
                    let view = workspace.editor().pane(pane).view();
                    if let Some(binding) = state.editor_bindings.get(&pane)
                        && let Some(adapter) = state.project.editor_adapter()
                    {
                        let search = workspace.editor().local_search(view);
                        match adapter.primary_visible_block(binding.session()) {
                            Ok(block) => {
                                let matches = local_find_matches(
                                    block.text(),
                                    search.query(),
                                    search.case_sensitive(),
                                    search.whole_word(),
                                );
                                effects.extend(
                                    workspace
                                        .editor_mut()
                                        .update(crate::EditorMessage::SetFindMatches(matches)),
                                );
                            }
                            Err(error) => {
                                self.status = Some(DesktopStatus::Error(error.to_string()))
                            }
                        }
                    }
                }

                if let EditorCenterMessage::Mounted {
                    pane,
                    view,
                    message: parchmint_editor_iced::MountedEditorMessage::Clipboard(intent),
                    ..
                } = &message
                {
                    return match Self::clipboard_task(id, state, *pane, *view, *intent) {
                        Ok(task) => task,
                        Err(error) => {
                            self.status = Some(DesktopStatus::Error(error));
                            Task::none()
                        }
                    };
                }

                if let EditorCenterMessage::Mounted {
                    pane,
                    view,
                    message:
                        parchmint_editor_iced::MountedEditorMessage::OpenSpellingMenu {
                            comment_range,
                            spelling_range,
                            link_target,
                            invocation_point,
                        },
                    ..
                } = message
                {
                    return Self::open_spelling_menu(
                        id,
                        state,
                        pane,
                        view,
                        comment_range,
                        spelling_range,
                        link_target,
                        invocation_point,
                    );
                }

                if let EditorCenterMessage::Mounted {
                    message: parchmint_editor_iced::MountedEditorMessage::OpenLink(url),
                    ..
                } = &message
                {
                    return Self::link_action_task(id, state, url.clone(), false);
                }

                // Hover cards are entirely presentation state. The editor
                // adapter need not refresh its document/session projection
                // on every pointer movement.
                if matches!(
                    &message,
                    EditorCenterMessage::Mounted {
                        message: parchmint_editor_iced::MountedEditorMessage::HoverComment { .. },
                        ..
                    }
                ) {
                    return Task::none();
                }

                match message {
                    EditorCenterMessage::DismissSpellingMenu => {
                        state.pending_spelling_menu = None;
                        state.spelling_menu = None;
                        return Task::none();
                    }
                    EditorCenterMessage::ChooseSpellingAction(action) => {
                        return Self::choose_spelling_action(id, state, action);
                    }
                    _ => {}
                }

                if let EditorCenterMessage::Mounted {
                    pane,
                    view,
                    message,
                    ..
                } = message
                {
                    let presentation_changed = matches!(
                        &message,
                        parchmint_editor_iced::MountedEditorMessage::Scroll { .. }
                            | parchmint_editor_iced::MountedEditorMessage::ViewportChanged(_)
                    );
                    let completed_word = completes_spellcheck_word(&message);
                    let prior_revision = state.editor_bindings.get(&pane).and_then(|binding| {
                        let session = binding.session();
                        state
                            .project
                            .editor_adapter()?
                            .revision(session.clone())
                            .ok()
                            .map(|revision| (session, revision))
                    });
                    let update = if let Some(binding) = state.editor_bindings.get(&pane) {
                        if binding.view() != view {
                            Err(parchmint_editor_api::EditorError::InvalidCommand {
                                reason: "mounted editor message view does not match binding",
                            })
                        } else {
                            binding.update(message)
                        }
                    } else {
                        state.editor_hosts.update_mounted(pane, view, message)
                    };
                    match update {
                        Ok(update) => {
                            if draft_initialization && update.document_changed() {
                                state.draft_initialization_committed = true;
                            }
                            let mut presentation_succeeded = true;
                            if presentation_changed
                                && let Some(binding) = state.editor_bindings.get(&pane)
                                && let Some(adapter) = state.project.editor_adapter()
                            {
                                match adapter.view_snapshot(binding.session(), view) {
                                    Ok(snapshot) => workspace.editor_mut().set_scroll_offset(
                                        pane,
                                        snapshot.presentation.pixel_scroll_y,
                                    ),
                                    Err(error) => {
                                        self.status = Some(DesktopStatus::Error(error.to_string()))
                                    }
                                }
                            }
                            if let Some(style_name) = state
                                .project
                                .project_ui
                                .as_ref()
                                .and_then(|project| {
                                    project.snapshot.project.styles.get(update.active_style())
                                })
                                .map(|style| style.display_name.clone())
                            {
                                workspace.editor_mut().update(
                                    crate::EditorMessage::SetActiveParagraphStyle(style_name),
                                );
                            }
                            if !update.document_changed() {
                                // Selection-only updates still transfer keyboard focus.
                                // Dropping this task leaves a previously focused Iced
                                // input and the mounted editor accepting the same keys.
                                return pane_focus_task;
                            }
                            if let Some(document_id) = workspace
                                .editor()
                                .pane(pane)
                                .active_document()
                                .map(str::to_owned)
                            {
                                workspace
                                    .editor_mut()
                                    .update(crate::EditorMessage::PromoteTab { pane, document_id });
                            }
                            if let Some(session) = state
                                .editor_bindings
                                .get(&pane)
                                .map(MountedEditorBinding::session)
                                && let Err(error) = Self::refresh_shared_editor_hosts(
                                    &state.editor_bindings,
                                    &session,
                                )
                            {
                                presentation_succeeded = false;
                                self.status = Some(DesktopStatus::Error(error));
                            }
                            let revision = update.revision();
                            let Some(session) = state
                                .editor_bindings
                                .get(&pane)
                                .map(MountedEditorBinding::session)
                            else {
                                self.status = Some(DesktopStatus::Error(
                                    "edited document has no mounted editor session".to_owned(),
                                ));
                                return Task::none();
                            };
                            workspace.update(ProjectMessage::MarkEditorDirty);
                            state.autosave.mark_dirty(session, revision, Instant::now());
                            if let Some(document) = state.mounted_documents.get(&pane) {
                                workspace.editor_mut().update(
                                    crate::EditorMessage::SetDocumentRevision {
                                        document_id: stable_id_string(document.as_bytes()),
                                        revision: revision.value(),
                                    },
                                );
                            }
                            let delay = if completed_word { 150 } else { 400 };
                            state
                                .pending_spellchecks
                                .insert(view, Instant::now() + Duration::from_millis(delay));
                            if draft_initialization && presentation_succeeded {
                                state.draft_initialization_succeeded = true;
                            }
                            return Task::none();
                        }
                        Err(parchmint_editor_api::EditorError::InvalidCommand { reason })
                            if reason == "mounted editor message has no host slot"
                                || reason
                                    == "mounted editor message view does not match host slot" =>
                        {
                            // The host was intentionally removed while Iced
                            // was dispatching its final event. A stale Canvas
                            // message is harmless and must not surface as an
                            // application error.
                            return Task::none();
                        }
                        Err(error) => {
                            if let Some((session, before)) = prior_revision
                                && let Some(adapter) = state.project.editor_adapter()
                                && let Ok(revision) = adapter.revision(session.clone())
                                && revision > before
                            {
                                if draft_initialization {
                                    state.draft_initialization_committed = true;
                                }
                                workspace.update(ProjectMessage::MarkEditorDirty);
                                state.autosave.mark_dirty(session, revision, Instant::now());
                                if let Some(document) = state.mounted_documents.get(&pane) {
                                    workspace.editor_mut().update(
                                        crate::EditorMessage::SetDocumentRevision {
                                            document_id: stable_id_string(document.as_bytes()),
                                            revision: revision.value(),
                                        },
                                    );
                                }
                            }
                            self.status = Some(DesktopStatus::Error(error.to_string()));
                        }
                    }
                } else if !effects.is_empty() {
                    let request_save = effects
                        .iter()
                        .any(|effect| matches!(effect, EditorEffect::RequestSave));
                    effects.retain(|effect| !matches!(effect, EditorEffect::RequestSave));
                    let editor_tasks = Self::editor_effect_tasks(id, state, effects);
                    if request_save {
                        if state.project_mutations.blocks_close()
                            || state.opaque_mutations.blocks_close()
                        {
                            state.autosave.explicit_save_waiting = true;
                            let retry = Self::retry_pending_mutations(id, state);
                            self.status = Some(DesktopStatus::Info(
                                "Finishing project changes before saving…".to_owned(),
                            ));
                            return Task::batch([editor_tasks, retry]);
                        }
                        let persist = Self::workspace_persist_task(id, state);
                        let save = self.start_projection_save(id, ProjectSaveKind::Explicit);
                        return Task::batch([editor_tasks, save, persist]);
                    }
                    return Task::batch([editor_tasks, pane_focus_task]);
                }
                pane_focus_task
            }
        }
    }

    fn project_effect_tasks(
        window: window::Id,
        executor: Option<NativeProjectEffectExecutor>,
        effects: Vec<ProjectEffect>,
        workspace: Option<&ProjectWorkspace>,
    ) -> Task<Message> {
        let Some(executor) = executor else {
            return Task::none();
        };
        Task::batch(effects.into_iter().map(|effect| {
            let opening_document = match &effect {
                ProjectEffect::OpenDocumentInPrimary(document)
                | ProjectEffect::OpenDocumentInCompanion(document) => {
                    workspace.and_then(|workspace| {
                        workspace
                            .editor()
                            .draft_transfer_attempt(document)
                            .map(|attempt| (document.clone(), attempt))
                    })
                }
                _ => None,
            };
            Self::project_effect_task(window, executor.clone(), None, effect, opening_document)
        }))
    }

    fn launch_project_mutation(
        window: window::Id,
        state: &mut NativeProjectState,
        ticket: ProjectMutationTicket,
    ) -> Task<Message> {
        let Some(executor) = state.effect_executor.clone() else {
            return Task::perform(async {}, move |_| Message::ProjectEffectFinished {
                window,
                mutation: Some(ticket),
                opening_document: None,
                result: Err(ProjectRuntimeError::InvalidEffect(
                    "project mutation executor is unavailable",
                )),
            });
        };
        if matches!(
            ticket.effect,
            ProjectEffect::CreateNamedSnapshot(_)
                | ProjectEffect::RestoreHistory { .. }
                | ProjectEffect::SetContinuityDecision { .. }
        ) {
            let prepared = (|| {
                let ports = state
                    .project
                    .ports()
                    .cloned()
                    .ok_or_else(|| "project persistence port is unavailable".to_owned())?;
                let adapter = state
                    .project
                    .editor_adapter()
                    .cloned()
                    .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
                Ok::<_, String>((ports, adapter, Self::projection_plans(state)?))
            })();
            let (ports, adapter, plans) = match prepared {
                Ok(prepared) => prepared,
                Err(message) => {
                    return Task::done(Message::ProjectEffectFinished {
                        window,
                        mutation: Some(ticket),
                        opening_document: None,
                        result: Err(ProjectRuntimeError::Port {
                            service: "History workflow",
                            message,
                        }),
                    });
                }
            };
            let session = ports.session();
            let saved = AutosaveTicket {
                dirty_sessions: state.autosave.dirty_sessions.clone(),
            };
            state.autosave.save_in_flight = true;
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::StartSave(workspace.project_revision()));
            }
            let effect = ticket.effect.clone();
            let operation = if matches!(ticket.effect, ProjectEffect::SetContinuityDecision { .. })
            {
                "save continuity decision"
            } else {
                "save History"
            };
            return Task::perform(
                Self::run_blocking_operation(operation, move || {
                    Ok(run_projection_sequence(
                        &plans,
                        |plan| {
                            Self::persist_projection(&ports, adapter.as_ref(), plan).map_err(
                                |message| ProjectRuntimeError::Port {
                                    service: "Project draft projection",
                                    message,
                                },
                            )
                        },
                        || {
                            iced::futures::executor::block_on(
                                executor.execute_project_effect(effect),
                            )
                        },
                    ))
                }),
                move |result| Message::HistoryWorkflowFinished {
                    window,
                    session,
                    mutation: ticket.clone(),
                    saved: saved.clone(),
                    result,
                },
            );
        }
        Self::project_effect_task(
            window,
            executor,
            Some(ticket.clone()),
            ticket.effect.clone(),
            None,
        )
    }

    fn launch_next_persistent_mutation(
        window: window::Id,
        state: &mut NativeProjectState,
    ) -> Task<Message> {
        if state.autosave.save_in_flight || state.autosave.recovery_projection_in_flight {
            return Task::none();
        }
        match next_persistent_mutation_lane(&state.project_mutations, &state.opaque_mutations) {
            Some(PersistentMutationLane::Opaque(_)) => {
                let pending = state
                    .opaque_mutations
                    .queued
                    .pop_front()
                    .expect("front was checked");
                let launch = Arc::clone(&pending.launch);
                state.opaque_mutations.active = Some(pending);
                launch(state)
            }
            Some(PersistentMutationLane::Project) => {
                let ticket = state
                    .project_mutations
                    .start_next()
                    .expect("project lane requires a queued ticket");
                for pending in &mut state.opaque_mutations.queued {
                    pending.prior_projects = pending.prior_projects.saturating_sub(1);
                }
                Self::launch_project_mutation(window, state, ticket)
            }
            None => Task::none(),
        }
    }

    fn after_persistent_mutation_terminal(
        &mut self,
        window: window::Id,
        terminal: PersistentMutationTerminal,
        error: Option<String>,
    ) -> Task<Message> {
        let mut resume_close = false;
        let mut resume_explicit = false;
        let mut close_filed_tab = None;
        let had_error = error.is_some();
        let succeeded = matches!(
            terminal,
            PersistentMutationTerminal::ProjectSucceeded(_)
                | PersistentMutationTerminal::OpaqueSucceeded(_)
        );
        let next = {
            let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                return Task::none();
            };
            match terminal {
                PersistentMutationTerminal::ProjectSucceeded(ticket)
                | PersistentMutationTerminal::ProjectUnchanged(ticket) => {
                    if matches!(ticket.effect, ProjectEffect::FileDraft { .. }) {
                        close_filed_tab = state
                            .workspace
                            .as_mut()
                            .and_then(|workspace| workspace.take_filed_close());
                    }
                    let next_synopsis = ticket
                        .synopsis_commit
                        .as_ref()
                        .and_then(|commit| state.synopsis_commits.finish(commit, true));
                    state.project_mutations.succeed(&ticket);
                    if succeeded && let Some(message) = project_effect_notification(&ticket.effect)
                    {
                        append_workspace_notification(
                            &mut state.notifications,
                            WorkspaceNotification::information(message),
                        );
                    }
                    if let Some(commit) = next_synopsis {
                        state.project_mutations.enqueue(ProjectMutationTicket {
                            effect: ProjectEffect::CommitSynopsis {
                                node_id: commit.node_id.clone(),
                                synopsis: commit.synopsis.clone(),
                            },
                            history_action: None,
                            synopsis_commit: Some(commit),
                        });
                    }
                }
                PersistentMutationTerminal::ProjectDiscarded(ticket) => {
                    if state.project_mutations.discard_active(&ticket)
                        && let Some(commit) = ticket.synopsis_commit.as_ref()
                    {
                        state.synopsis_commits.finish(commit, false);
                    }
                }
                PersistentMutationTerminal::ProjectEffectFailed(ticket) => {
                    Self::record_failed_project_mutation(state, ticket);
                }
                PersistentMutationTerminal::ProjectSaveFailed(ticket) => {
                    state.project_mutations.fail_save(ticket);
                }
                PersistentMutationTerminal::OpaqueSucceeded(token) => {
                    state.opaque_mutations.finish(token);
                }
                PersistentMutationTerminal::OpaqueDiscarded(token) => {
                    state.opaque_mutations.discard_active(token);
                }
                PersistentMutationTerminal::OpaqueFailed(token) => {
                    state.opaque_mutations.fail_effect(token);
                }
                PersistentMutationTerminal::OpaqueSaveFailed(token) => {
                    state.opaque_mutations.fail_save(token);
                }
            }
            if let Some(error) = error {
                self.status = Some(DesktopStatus::Error(error.clone()));
                append_workspace_notification(
                    &mut state.notifications,
                    WorkspaceNotification::error(error.clone()),
                );
                if state.autosave.close_after_save {
                    state.autosave.close_after_save = false;
                    self.closing_windows.remove(&window);
                    self.close_failures.insert(state.project.window, error);
                }
            }
            let next = if had_error {
                Task::none()
            } else {
                Self::launch_next_persistent_mutation(window, state)
            };
            let drained = state.project_mutations.queued.is_empty()
                && state.project_mutations.active.is_none()
                && state.opaque_mutations.queued.is_empty()
                && state.opaque_mutations.active.is_none();
            if drained && !had_error {
                resume_close = state.autosave.close_after_save
                    && !state.project_mutations.blocks_close()
                    && !state.opaque_mutations.blocks_close();
                resume_explicit = state.autosave.explicit_save_waiting
                    && !state.project_mutations.blocks_close()
                    && !state.opaque_mutations.blocks_close();
            }
            if succeeded {
                Task::batch([Self::workspace_persist_task(window, state), next])
            } else {
                next
            }
        };
        let next = if let Some((pane, document_id)) = close_filed_tab {
            Task::batch([
                next,
                Task::done(Message::ProjectSurface {
                    window,
                    message: ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                        crate::EditorMessage::CloseTab { pane, document_id },
                    )),
                }),
            ])
        } else {
            next
        };
        if resume_close {
            Task::batch([next, self.continue_close_window(window)])
        } else if resume_explicit {
            Task::batch([
                next,
                self.start_projection_save(window, ProjectSaveKind::Explicit),
            ])
        } else {
            next
        }
    }

    fn retry_project_mutation(window: window::Id, state: &mut NativeProjectState) -> Task<Message> {
        if state.autosave.save_in_flight || state.autosave.recovery_projection_in_flight {
            return Task::none();
        }
        if let Some(ticket) = state.project_mutations.retry_failed_save() {
            let Some(ports) = state.project.ports().cloned() else {
                state.project_mutations.fail_save(ticket);
                return Task::none();
            };
            state.autosave.save_in_flight = true;
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::StartSave(workspace.project_revision()));
            }
            return Self::save_task(
                window,
                ports,
                ProjectSaveKind::Structural,
                SavePurpose::ProjectMutation(ticket),
            );
        }
        let Some(ticket) = state.project_mutations.retry_failed_effect() else {
            return Task::none();
        };
        if let Some(commit) = ticket.synopsis_commit.as_ref() {
            state.synopsis_commits.in_flight = Some(commit.clone());
        }
        Self::launch_project_mutation(window, state, ticket)
    }

    fn retry_pending_mutations(
        window: window::Id,
        state: &mut NativeProjectState,
    ) -> Task<Message> {
        if state.project_mutations.failed_save.is_some()
            || state.project_mutations.failed_effect.is_some()
        {
            return Self::retry_project_mutation(window, state);
        }
        if let Some(failed) = state.opaque_mutations.failed_effect.take() {
            let launch = Arc::clone(&failed.launch);
            state.opaque_mutations.active = Some(failed);
            return launch(state);
        }
        if let Some(token) = state.opaque_mutations.failed_save.take() {
            let Some(ports) = state.project.ports().cloned() else {
                state.opaque_mutations.failed_save = Some(token);
                return Task::none();
            };
            state.opaque_mutations.active = Some(PendingOpaqueMutation {
                token,
                prior_projects: 0,
                launch: Arc::new(|_| Task::none()),
            });
            state.autosave.save_in_flight = true;
            let revision = state
                .workspace
                .as_ref()
                .map_or(0, |workspace| workspace.project_revision());
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::StartSave(revision));
            }
            return Self::save_task(
                window,
                ports,
                ProjectSaveKind::Structural,
                SavePurpose::OpaqueMutation(token),
            );
        }
        Task::none()
    }

    fn project_effect_task(
        window: window::Id,
        executor: NativeProjectEffectExecutor,
        mutation: Option<ProjectMutationTicket>,
        effect: ProjectEffect,
        opening_document: Option<(String, u64)>,
    ) -> Task<Message> {
        Task::perform(executor.execute_project_effect(effect), move |result| {
            Message::ProjectEffectFinished {
                window,
                mutation,
                opening_document,
                result,
            }
        })
    }

    fn queue_synopsis_commit_task(
        queue: &mut SynopsisCommitQueue,
        mutations: &mut ProjectMutationState,
        node_id: String,
        synopsis: String,
    ) -> Task<Message> {
        let Some(commit) = queue.enqueue(SynopsisCommit { node_id, synopsis }) else {
            return Task::none();
        };
        let effect = ProjectEffect::CommitSynopsis {
            node_id: commit.node_id.clone(),
            synopsis: commit.synopsis.clone(),
        };
        mutations.enqueue(ProjectMutationTicket {
            effect,
            history_action: None,
            synopsis_commit: Some(commit),
        });
        Task::none()
    }

    fn enqueue_deferred_inspector_commit(state: &mut NativeProjectState, effect: ProjectEffect) {
        match effect {
            ProjectEffect::CommitSynopsis { node_id, synopsis } => {
                let _ = Self::queue_synopsis_commit_task(
                    &mut state.synopsis_commits,
                    &mut state.project_mutations,
                    node_id,
                    synopsis,
                );
            }
            effect @ (ProjectEffect::CommitNodeTitle { .. }
            | ProjectEffect::CommitMetadataValue { .. }
            | ProjectEffect::UpsertMetadataField(_)) => {
                state.project_mutations.enqueue(ProjectMutationTicket {
                    effect,
                    history_action: None,
                    synopsis_commit: None,
                });
            }
            _ => unreachable!("only Inspector text effects may be deferred"),
        }
    }

    fn begin_toolbar_comment(state: &mut NativeProjectState) -> Result<(), String> {
        let workspace = state
            .workspace
            .as_mut()
            .ok_or("project workspace is unavailable")?;
        let pane = workspace.editor().focused_pane();
        let binding = state
            .editor_bindings
            .get(&pane)
            .ok_or("Open a document before adding a note.")?;
        if state.mounted_documents.get(&pane).is_some_and(|document| {
            !mount_matches_active_document(
                workspace.editor().pane(pane).active_document(),
                *document,
            )
        }) {
            return Err("The selected document is still opening.".into());
        }
        let adapter = state
            .project
            .editor_adapter()
            .ok_or("project editor adapter is unavailable")?;
        let session = binding.session();
        let view = binding.view();
        let revision = adapter
            .revision(session.clone())
            .map_err(|error| error.to_string())?;
        let selection = adapter
            .selection(session.clone(), view)
            .map_err(|error| error.to_string())?;
        let block = adapter
            .primary_visible_block(session.clone())
            .map_err(|error| error.to_string())?;
        let geometry = adapter
            .geometry(session, view, block.block())
            .map_err(|error| error.to_string())?;
        let bounds = geometry
            .selection_rectangles(selection)
            .first()
            .copied()
            .or_else(|| geometry.caret(selection.head()));
        let anchor_bounds = bounds.map_or(crate::Rect::new(24.0, 24.0, 1.0, 20.0), |bounds| {
            crate::Rect::new(bounds.x, bounds.y, bounds.width, bounds.height)
        });
        workspace
            .editor_mut()
            .update(crate::EditorMessage::BeginCommentAtSelection {
                pane,
                anchor_bounds,
            });
        workspace
            .editor_mut()
            .capture_comment_selection(revision, selection);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn open_spelling_menu(
        window: window::Id,
        state: &mut NativeProjectState,
        pane: EditorPane,
        view: ViewId,
        comment_range: EditorSelection,
        spelling_range: Option<EditorSelection>,
        link_target: Option<String>,
        invocation_point: (f32, f32),
    ) -> Task<Message> {
        let issue = spelling_range.and_then(|range| {
            state
                .spelling_issues
                .get(&view)
                .and_then(|issues| issues.iter().find(|issue| issue.range == range))
                .cloned()
        });
        let Some(binding) = state.editor_bindings.get(&pane) else {
            return Task::none();
        };
        if binding.view() != view {
            return Task::none();
        }
        let Some(adapter) = state.project.editor_adapter() else {
            return Task::none();
        };
        let session = binding.session();
        let revision = match adapter.revision(session.clone()) {
            Ok(revision) => revision,
            Err(_error) => {
                return Task::none();
            }
        };
        let block = match adapter.primary_visible_block(session.clone()) {
            Ok(block) => block,
            Err(_error) => {
                return Task::none();
            }
        };
        let anchor_range = issue
            .as_ref()
            .map(|issue| issue.range)
            .unwrap_or(comment_range);
        let rectangles = match adapter.geometry(session.clone(), view, block.block()) {
            Ok(geometry) if anchor_range.is_collapsed() => {
                geometry.caret(anchor_range.head()).into_iter().collect()
            }
            Ok(geometry) => geometry.selection_rectangles(anchor_range),
            Err(_error) => {
                return Task::none();
            }
        };
        let Some(first) = rectangles.first().copied() else {
            return Task::none();
        };
        let word_bounds = crate::Rect::new(first.x, first.y, first.width, first.height);
        let viewport = match adapter.view_snapshot(session.clone(), view) {
            Ok(snapshot) => snapshot.presentation.viewport,
            Err(_) => return Task::none(),
        };
        let in_project_dictionary = state.project.project_ui.as_ref().is_some_and(|project| {
            issue
                .as_ref()
                .is_some_and(|issue| project.snapshot.project.dictionary.contains(&issue.word))
        });
        state.pending_spelling_menu = Some(NativeSpellingMenuContext {
            pane,
            view,
            editor_session: session,
            revision,
            word: issue
                .as_ref()
                .map(|issue| issue.word.clone())
                .unwrap_or_default(),
            range: anchor_range,
            comment_range,
            comment_anchor_bounds: word_bounds,
        });
        let request = SpellingMenuRequest::new(
            pane,
            issue
                .as_ref()
                .map(|issue| issue.word.clone())
                .unwrap_or_else(|| "Note".into()),
            word_bounds,
            crate::Rect::new(0.0, 0.0, viewport.width, viewport.height),
        )
        .with_invocation_point(Point::new(invocation_point.0, invocation_point.1))
        .with_suggestions(
            issue
                .as_ref()
                .map(|issue| issue.suggestions.clone())
                .unwrap_or_default(),
        )
        .with_dictionary_membership(in_project_dictionary, false)
        .with_spelling_actions(issue.is_some())
        .with_link_target(link_target);
        let Some(workspace) = state.workspace.as_mut() else {
            return Task::none();
        };
        let effects = workspace
            .editor_mut()
            .update(crate::EditorMessage::OpenSpellingMenu(request));
        Self::editor_effect_tasks(window, state, effects)
    }

    fn choose_spelling_action(
        window: window::Id,
        state: &mut NativeProjectState,
        action: SpellingMenuAction,
    ) -> Task<Message> {
        if let SpellingMenuAction::CopyLink(url) = action {
            state.spelling_menu = None;
            state.pending_spelling_menu = None;
            return Self::link_action_task(window, state, url, true);
        }
        let Some(context) = state.pending_spelling_menu.take() else {
            return Task::none();
        };
        state.spelling_menu = None;
        let Some(binding) = state.editor_bindings.get(&context.pane) else {
            return Task::none();
        };
        let Some(adapter) = state.project.editor_adapter() else {
            return Task::none();
        };
        if binding.view() != context.view
            || binding.session() != context.editor_session
            || adapter.revision(binding.session()).ok() != Some(context.revision)
        {
            return Task::none();
        }
        if let SpellingMenuAction::Edit(command) = action {
            if let Some(workspace) = state.workspace.as_mut() {
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::FocusPane(context.pane));
            }
            let clipboard = match command {
                "Cut" => Some(MountedEditorClipboardIntent::Cut),
                "Copy" => Some(MountedEditorClipboardIntent::Copy),
                "Paste" => Some(MountedEditorClipboardIntent::Paste),
                _ => None,
            };
            if let Some(intent) = clipboard {
                return Self::clipboard_task(window, state, context.pane, context.view, intent)
                    .unwrap_or_else(|_| Task::none());
            }
            if command == "Select all" {
                if let Some(binding) = state.editor_bindings.get(&context.pane) {
                    let _ =
                        binding.update(parchmint_editor_iced::MountedEditorMessage::KeyCommand(
                            parchmint_editor_iced::MountedEditorKeyCommand::SelectAll,
                        ));
                }
                return Task::none();
            }
            let effects = state
                .workspace
                .as_mut()
                .map(|workspace| {
                    workspace.editor_mut().update(if command == "Undo" {
                        crate::EditorMessage::Undo
                    } else {
                        crate::EditorMessage::Redo
                    })
                })
                .unwrap_or_default();
            return Self::editor_effect_tasks(window, state, effects);
        }
        if action == SpellingMenuAction::AddComment {
            if adapter
                .execute(
                    binding.session(),
                    EditorCommandOrigin::new(context.view),
                    AdapterEditorCommand::new(
                        context.revision,
                        EditorCommandKind::SetSelection {
                            selection: context.comment_range,
                        },
                    ),
                )
                .is_err()
            {
                return Task::none();
            }
            let Some(workspace) = state.workspace.as_mut() else {
                return Task::none();
            };
            workspace
                .editor_mut()
                .update(crate::EditorMessage::BeginCommentAtSelection {
                    pane: context.pane,
                    anchor_bounds: context.comment_anchor_bounds,
                });
            workspace
                .editor_mut()
                .capture_comment_selection(context.revision, context.comment_range);
            // The contextual command is a direct invitation to write. Once
            // the anchored composer is rendered, place the insertion point
            // there so an author can type immediately.
            return iced::widget::operation::focus(crate::HarnessTarget::CommentDraft.id());
        }
        if action == SpellingMenuAction::Ignore {
            let mut remaining_issues = state
                .spelling_issues
                .get(&context.view)
                .cloned()
                .unwrap_or_default();
            remaining_issues.retain(|issue| issue.range != context.range);
            let remaining = remaining_issues
                .iter()
                .map(|issue| {
                    SpellingDecoration::new(
                        issue.word.clone(),
                        crate::FindMatch::new(
                            issue.range.start().value(),
                            issue.range.end().value(),
                        ),
                    )
                })
                .collect::<Vec<_>>();
            let shared_views = state
                .editor_bindings
                .values()
                .filter(|binding| binding.session() == context.editor_session)
                .map(MountedEditorBinding::view)
                .collect::<Vec<_>>();
            let Some(workspace) = state.workspace.as_mut() else {
                return Task::none();
            };
            let mut effects = Vec::new();
            for view in shared_views {
                state.spelling_issues.insert(view, remaining_issues.clone());
                effects.extend(workspace.editor_mut().update(
                    crate::EditorMessage::SetSpellingDecorations {
                        view,
                        decorations: remaining.clone(),
                    },
                ));
            }
            return Self::editor_effect_tasks(window, state, effects);
        }
        if let Err(_error) = adapter.execute(
            binding.session(),
            EditorCommandOrigin::new(context.view),
            AdapterEditorCommand::new(
                context.revision,
                EditorCommandKind::SetSelection {
                    selection: context.range,
                },
            ),
        ) {
            return Task::none();
        }
        if !matches!(action, SpellingMenuAction::Replace(_)) {
            state.refresh_spellcheck_view = Some(context.view);
        }
        let Some(workspace) = state.workspace.as_mut() else {
            return Task::none();
        };
        let effects = workspace
            .editor_mut()
            .update(crate::EditorMessage::ChooseSpellingAction {
                pane: context.pane,
                word: context.word,
                action,
            });
        Self::editor_effect_tasks(window, state, effects)
    }

    fn link_action_task(
        window: window::Id,
        state: &NativeProjectState,
        url: String,
        copy: bool,
    ) -> Task<Message> {
        if !copy && let Some(document) = url.strip_prefix("parchmint://document/") {
            return state
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.explorer().node_id_for_document(document))
                .map(|node| {
                    Task::done(Message::ProjectSurface {
                        window,
                        message: ProjectSurfaceMessage::Project(ProjectMessage::OpenHierarchyNode(
                            node.to_owned(),
                        )),
                    })
                })
                .unwrap_or_else(|| {
                    Task::done(Message::LinkActionFinished {
                        window,
                        result: Err("This linked document is no longer in the project.".into()),
                    })
                });
        }
        let Some(ports) = state.project.ports().cloned() else {
            return Task::none();
        };
        let capability = state.project.window;
        Task::perform(
            async move {
                let access = ports.access().map_err(|error| error.to_string())?;
                let platform = access
                    .platform_services()
                    .map_err(|error| error.to_string())?;
                let result = if copy {
                    platform
                        .clipboard
                        .write(capability, ClipboardContent::plain_text(url))
                        .await
                } else {
                    let intent = parchmint_platform_api::ValidatedExternalIntent::browser_url(url)
                        .map_err(|error| error.to_string())?;
                    platform.external_open.open(capability, intent).await
                }
                .map_err(|error| error.to_string())?;
                if result.window() != capability {
                    return Err("Link action returned for a closed window".to_owned());
                }
                Ok(())
            },
            move |result| Message::LinkActionFinished { window, result },
        )
    }

    fn clipboard_task(
        window: window::Id,
        state: &mut NativeProjectState,
        pane: EditorPane,
        view: ViewId,
        intent: MountedEditorClipboardIntent,
    ) -> Result<Task<Message>, String> {
        let binding = state
            .editor_bindings
            .get(&pane)
            .ok_or_else(|| "clipboard action targets an unmounted editor".to_owned())?;
        if binding.view() != view {
            return Err("clipboard action view does not match the mounted editor".to_owned());
        }
        let adapter = state
            .project
            .editor_adapter()
            .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
        let editor_session = binding.session();
        let (revision, selection, plain_text) = match intent {
            MountedEditorClipboardIntent::Copy | MountedEditorClipboardIntent::Cut => {
                let Some(content) = adapter
                    .selection_clipboard(editor_session.clone(), view)
                    .map_err(|error| error.to_string())?
                else {
                    binding.restore_focus().map_err(|error| error.to_string())?;
                    return Ok(Task::none());
                };
                (
                    content.revision(),
                    content.selection(),
                    Some(content.plain_text().to_owned()),
                )
            }
            MountedEditorClipboardIntent::Paste
            | MountedEditorClipboardIntent::PasteWithoutFormatting => (
                adapter
                    .revision(editor_session.clone())
                    .map_err(|error| error.to_string())?,
                adapter
                    .selection(editor_session.clone(), view)
                    .map_err(|error| error.to_string())?,
                None,
            ),
        };
        let request = NativeClipboardRequest {
            capability: state.project.window,
            project_session: state.project.session,
            pane,
            view,
            editor_session,
            revision,
            selection,
            intent,
        };
        let ports = state
            .project
            .ports()
            .cloned()
            .ok_or_else(|| "project clipboard port is unavailable".to_owned())?;

        match plain_text {
            Some(plain_text) => {
                let capability = request.capability;
                let completion = request.clone();
                Ok(Task::perform(
                    async move {
                        let access = ports.access().map_err(|error| error.to_string())?;
                        let result = access
                            .platform_services()
                            .map_err(|error| error.to_string())?
                            .clipboard
                            .write(capability, ClipboardContent::plain_text(plain_text))
                            .await
                            .map_err(|error| error.to_string())?;
                        if result.window() != capability {
                            return Err("clipboard write returned for a stale window".to_owned());
                        }
                        Ok(())
                    },
                    move |result| Message::ClipboardWriteFinished {
                        window,
                        request: completion,
                        result,
                    },
                ))
            }
            None => {
                let capability = request.capability;
                let completion = request.clone();
                Ok(Task::perform(
                    async move {
                        let access = ports.access().map_err(|error| error.to_string())?;
                        let result = access
                            .platform_services()
                            .map_err(|error| error.to_string())?
                            .clipboard
                            .read(capability, ClipboardFormats::plain_text_and_html())
                            .await
                            .map_err(|error| error.to_string())?;
                        if result.window() != capability {
                            return Err("clipboard read returned for a stale window".to_owned());
                        }
                        Ok(result.into_value())
                    },
                    move |result| Message::ClipboardReadFinished {
                        window,
                        request: completion,
                        result,
                    },
                ))
            }
        }
    }

    fn finish_clipboard_write(
        &mut self,
        window: window::Id,
        request: NativeClipboardRequest,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.project_windows.get(&request.capability) != Some(&window) {
            self.status = Some(DesktopStatus::Error(
                "clipboard completion targets a stale window".to_owned(),
            ));
            return Task::none();
        }
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            self.status = Some(DesktopStatus::Error(
                "clipboard completion targets a closed window".to_owned(),
            ));
            return Task::none();
        };
        if state.history_restore_is_busy() {
            return Task::none();
        }
        let binding = match clipboard_target(state, &request) {
            Ok(binding) => binding,
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                return Task::none();
            }
        };
        if request.intent == MountedEditorClipboardIntent::Copy {
            match result {
                Ok(()) => {
                    self.status = binding
                        .restore_focus()
                        .err()
                        .map(|error| DesktopStatus::Error(error.to_string()));
                }
                Err(error) => {
                    let _ = binding.restore_focus();
                    self.status = Some(DesktopStatus::Error(error));
                }
            }
            return Task::none();
        }
        if request.intent != MountedEditorClipboardIntent::Cut {
            self.status = Some(DesktopStatus::Error(
                "clipboard write completion has the wrong intent".to_owned(),
            ));
            return Task::none();
        }
        let Some(adapter) = state.project.editor_adapter().cloned() else {
            self.status = Some(DesktopStatus::Error(
                "project editor adapter is unavailable".to_owned(),
            ));
            return Task::none();
        };
        let mutation = apply_completed_cut(adapter.as_ref(), binding, &request, result);
        self.finish_clipboard_mutation(window, mutation)
    }

    fn finish_clipboard_read(
        &mut self,
        window: window::Id,
        request: NativeClipboardRequest,
        result: Result<UntrustedClipboardContent, String>,
    ) -> Task<Message> {
        if self.project_windows.get(&request.capability) != Some(&window) {
            self.status = Some(DesktopStatus::Error(
                "clipboard completion targets a stale window".to_owned(),
            ));
            return Task::none();
        }
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            self.status = Some(DesktopStatus::Error(
                "clipboard completion targets a closed window".to_owned(),
            ));
            return Task::none();
        };
        if state.history_restore_is_busy() {
            return Task::none();
        }
        let binding = match clipboard_target(state, &request) {
            Ok(binding) => binding,
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                return Task::none();
            }
        };
        if !matches!(
            request.intent,
            MountedEditorClipboardIntent::Paste
                | MountedEditorClipboardIntent::PasteWithoutFormatting
        ) {
            self.status = Some(DesktopStatus::Error(
                "clipboard read completion has the wrong intent".to_owned(),
            ));
            return Task::none();
        }
        let source = match result {
            Ok(source) => source,
            Err(error) => {
                let _ = binding.restore_focus();
                self.status = Some(DesktopStatus::Error(error));
                return Task::none();
            }
        };
        let Some(adapter) = state.project.editor_adapter().cloned() else {
            self.status = Some(DesktopStatus::Error(
                "project editor adapter is unavailable".to_owned(),
            ));
            return Task::none();
        };
        let mutation = apply_completed_paste(adapter.as_ref(), binding, &request, &source);
        self.finish_clipboard_mutation(window, mutation)
    }

    fn finish_clipboard_mutation(
        &mut self,
        window: window::Id,
        mutation: Result<Option<ClipboardMutation>, String>,
    ) -> Task<Message> {
        let mutation = match mutation {
            Ok(Some(mutation)) => mutation,
            Ok(None) => {
                self.status = None;
                return Task::none();
            }
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                return Task::none();
            }
        };
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            self.status = Some(DesktopStatus::Error(
                "clipboard mutation completed for a closed window".to_owned(),
            ));
            return Task::none();
        };
        let Some(workspace) = state.workspace.as_mut() else {
            self.status = Some(DesktopStatus::Error(
                "project workspace is unavailable".to_owned(),
            ));
            return Task::none();
        };
        if let Some(style_name) = state
            .project
            .project_ui
            .as_ref()
            .and_then(|project| project.snapshot.project.styles.get(mutation.active_style))
            .map(|style| style.display_name.clone())
        {
            workspace
                .editor_mut()
                .update(crate::EditorMessage::SetActiveParagraphStyle(style_name));
        }
        workspace.update(ProjectMessage::MarkEditorDirty);
        state
            .autosave
            .mark_dirty(mutation.editor_session, mutation.revision, Instant::now());
        Self::sync_live_editor_revisions(state);
        self.status = mutation
            .presentation_error
            .map(DesktopStatus::Error)
            .or_else(|| mutation.feedback.map(DesktopStatus::Info));
        Task::none()
    }

    fn editor_effect_tasks(
        window: window::Id,
        state: &mut NativeProjectState,
        effects: Vec<EditorEffect>,
    ) -> Task<Message> {
        Self::editor_effect_tasks_checked(window, state, effects, None).0
    }

    fn editor_effect_tasks_checked(
        window: window::Id,
        state: &mut NativeProjectState,
        effects: Vec<EditorEffect>,
        initializing: Option<(ViewId, &str)>,
    ) -> (Task<Message>, bool) {
        let mut tasks = Vec::new();
        let mut commands_succeeded = true;
        for effect in effects {
            // Authoring uses the document and selection which received the
            // action. Sending it through a task would resolve a reused view
            // only after a later input event or tab switch.
            if let EditorEffect::Command { view, command } = effect {
                if state.workspace.as_ref().is_some_and(|workspace| {
                    [EditorPane::Primary, EditorPane::Companion]
                        .into_iter()
                        .any(|pane| {
                            let current = workspace.editor().pane(pane);
                            current.view() == view
                                && current.active_document().is_some_and(|id| {
                                    workspace.editor().scratch(id).is_some()
                                        && initializing != Some((view, id))
                                })
                        })
                }) {
                    commands_succeeded = false;
                    continue;
                }
                let comments_changed = updates_comment_threads(&command);
                let comment_command = comments_changed.then(|| command.clone());
                let blocked_by_restore = state.history_restore_is_busy();
                match Self::apply_editor_command(state, view, command) {
                    Ok(Some((session, revision))) => {
                        if let Some(workspace) = state.workspace.as_mut() {
                            if let Some(pane) = [EditorPane::Primary, EditorPane::Companion]
                                .into_iter()
                                .find(|pane| workspace.editor().pane(*pane).view() == view)
                                && let Some(document_id) = workspace
                                    .editor()
                                    .pane(pane)
                                    .active_document()
                                    .map(str::to_owned)
                            {
                                workspace
                                    .editor_mut()
                                    .update(crate::EditorMessage::PromoteTab { pane, document_id });
                            }
                            if let Some(command) = comment_command.as_ref() {
                                workspace.editor_mut().complete_comment_command(command);
                            }
                            if comments_changed
                                && let Some(adapter) = state.project.editor_adapter()
                                && let Ok(projection) = iced::futures::executor::block_on(
                                    adapter.project(session.clone(), revision),
                                )
                            {
                                workspace.editor_mut().reconcile_document_comments(
                                    &stable_id_string(projection.document_id().as_bytes()),
                                    projection.comments(),
                                );
                            }
                            workspace.update(ProjectMessage::MarkEditorDirty);
                        }
                        state.autosave.mark_dirty(session, revision, Instant::now());
                        state.pending_spellchecks.insert(view, Instant::now());
                    }
                    Ok(None) => commands_succeeded &= !blocked_by_restore,
                    Err(error) => {
                        commands_succeeded = false;
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace.report_error("editor", error);
                        }
                    }
                }
                continue;
            }
            if let EditorEffect::MountDocument { document_id, .. } = &effect
                && state.workspace.as_ref().is_some_and(|workspace| {
                    workspace.editor().scratch(document_id).is_some()
                        && !workspace.editor().initial_prose_pending(document_id)
                })
            {
                continue;
            }
            let Some(executor) = state.effect_executor.clone() else {
                continue;
            };
            let view = match &effect {
                EditorEffect::MountDocument { view, .. }
                | EditorEffect::UnmountView { view, .. }
                | EditorEffect::SetSearchDecorations { view, .. }
                | EditorEffect::SetSpellcheckDecorations { view, .. }
                | EditorEffect::NavigateCommentAnchor { view, .. }
                | EditorEffect::RestoreEditorFocus { view } => Some(*view),
                _ => None,
            };
            let target = state.workspace.as_ref().and_then(|workspace| {
                [EditorPane::Primary, EditorPane::Companion]
                    .into_iter()
                    .find_map(|pane| {
                        let current = workspace.editor().pane(pane);
                        (Some(current.view()) == view).then_some((pane, current.mount_generation()))
                    })
            });
            let draft_mount = match &effect {
                EditorEffect::MountDocument { document_id, .. } => {
                    state.workspace.as_ref().and_then(|workspace| {
                        workspace
                            .editor()
                            .initial_prose_pending(document_id)
                            .then(|| workspace.editor().draft_transfer_attempt(document_id))
                            .flatten()
                            .map(|attempt| (document_id.clone(), attempt))
                    })
                }
                _ => None,
            };
            let project_mutations = &state.project_mutations;
            let opaque_mutations = &mut state.opaque_mutations;
            let mutation = editor_effect_requires_durability(&effect)
                .then(|| opaque_mutations.begin(OpaqueMutationKind::ProjectDictionary));
            if let Some(token) = mutation {
                let lane_is_idle =
                    !project_mutations.blocks_close() && !opaque_mutations.blocks_close();
                if lane_is_idle {
                    let retry_effect = effect.clone();
                    opaque_mutations.active = Some(PendingOpaqueMutation {
                        token,
                        prior_projects: 0,
                        launch: Arc::new(move |state| {
                            let Some(executor) = state.effect_executor.clone() else {
                                return Task::perform(async {}, move |_| {
                                    Message::EditorEffectFinished {
                                        window,
                                        mutation: Some(token),
                                        target: None,
                                        draft_mount: None,
                                        result: Err(ProjectRuntimeError::InvalidEffect(
                                            "project dictionary executor is unavailable",
                                        )),
                                    }
                                });
                            };
                            Task::perform(
                                executor.execute_editor_effect(retry_effect.clone()),
                                move |result| Message::EditorEffectFinished {
                                    window,
                                    mutation: Some(token),
                                    target: None,
                                    draft_mount: None,
                                    result,
                                },
                            )
                        }),
                    });
                    let executor = executor.clone();
                    tasks.push(Task::perform(
                        executor.execute_editor_effect(effect),
                        move |result| Message::EditorEffectFinished {
                            window,
                            mutation: Some(token),
                            target: None,
                            draft_mount: None,
                            result,
                        },
                    ));
                } else {
                    let retry_effect = effect.clone();
                    opaque_mutations.enqueue(token, project_mutations.queued.len(), move |state| {
                        let Some(executor) = state.effect_executor.clone() else {
                            return Task::perform(async {}, move |_| {
                                Message::EditorEffectFinished {
                                    window,
                                    mutation: Some(token),
                                    target: None,
                                    draft_mount: None,
                                    result: Err(ProjectRuntimeError::InvalidEffect(
                                        "project dictionary executor is unavailable",
                                    )),
                                }
                            });
                        };
                        Task::perform(
                            executor.execute_editor_effect(retry_effect.clone()),
                            move |result| Message::EditorEffectFinished {
                                window,
                                mutation: Some(token),
                                target: None,
                                draft_mount: None,
                                result,
                            },
                        )
                    });
                }
            } else {
                let executor = executor.clone();
                tasks.push(Task::perform(
                    executor.execute_editor_effect(effect),
                    move |result| Message::EditorEffectFinished {
                        window,
                        mutation: None,
                        target,
                        draft_mount,
                        result,
                    },
                ));
            }
        }
        (Task::batch(tasks), commands_succeeded)
    }

    fn finish_project_effect(
        &mut self,
        window: window::Id,
        mutation: Option<ProjectMutationTicket>,
        opaque_mutation: Option<OpaqueMutationToken>,
        result: Result<ProjectEffectCompletion, ProjectRuntimeError>,
    ) -> Task<Message> {
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            return Task::none();
        };
        let history_action = mutation.as_ref().and_then(|ticket| ticket.history_action);
        match result {
            Ok(ProjectEffectCompletion::Unchanged) => {
                let terminal = mutation
                    .map(PersistentMutationTerminal::ProjectUnchanged)
                    .or_else(|| opaque_mutation.map(PersistentMutationTerminal::OpaqueDiscarded));
                terminal.map_or_else(Task::none, |terminal| {
                    self.after_persistent_mutation_terminal(window, terminal, None)
                })
            }
            Ok(
                completion @ (ProjectEffectCompletion::WorkflowSnapshot(_)
                | ProjectEffectCompletion::AdoptedSnapshot(_)),
            ) => {
                let (snapshot, adopted_from_github) = match completion {
                    ProjectEffectCompletion::WorkflowSnapshot(snapshot) => (snapshot, false),
                    ProjectEffectCompletion::AdoptedSnapshot(snapshot) => (snapshot, true),
                    _ => unreachable!(),
                };
                let created_draft = match mutation.as_ref().map(|ticket| &ticket.effect) {
                    Some(ProjectEffect::CreateDraft { pane, scratch_id }) => snapshot
                        .project
                        .nodes
                        .children(parchmint_domain::NodeId::unfiled_root())
                        .last()
                        .and_then(|id| snapshot.project.nodes.get(*id))
                        .and_then(|node| match node.kind {
                            parchmint_domain::NodeKind::Document(document) => Some((
                                *pane,
                                scratch_id.clone(),
                                stable_id_string(document.as_bytes()),
                                node.title.clone(),
                            )),
                            _ => None,
                        }),
                    Some(ProjectEffect::FileDraft { node_id, .. })
                        if node_id.starts_with("scratch-") =>
                    {
                        let pane = state.workspace.as_ref().and_then(|workspace| {
                            [EditorPane::Primary, EditorPane::Companion]
                                .into_iter()
                                .find(|pane| {
                                    workspace
                                        .editor()
                                        .pane(*pane)
                                        .tabs()
                                        .iter()
                                        .any(|tab| tab.id() == node_id)
                                })
                        });
                        snapshot.project.nodes.iter().find_map(|(id, node)| {
                            if state
                                .project
                                .project_ui
                                .as_ref()
                                .is_some_and(|ui| ui.snapshot.project.nodes.get(*id).is_some())
                            {
                                return None;
                            }
                            match node.kind {
                                parchmint_domain::NodeKind::Document(document) => Some((
                                    pane?,
                                    node_id.clone(),
                                    stable_id_string(document.as_bytes()),
                                    node.title.clone(),
                                )),
                                _ => None,
                            }
                        })
                    }
                    _ => None,
                };
                let restored_document = match mutation.as_ref().map(|ticket| &ticket.effect) {
                    Some(ProjectEffect::RestoreHistory {
                        scope: crate::HistoryRestoreScope::Document { document_id },
                        ..
                    }) => stable_id_bytes(document_id)
                        .ok()
                        .map(parchmint_domain::DocumentId::from_bytes),
                    _ => None,
                };
                let restoring_history = adopted_from_github
                    || matches!(
                        mutation.as_ref().map(|ticket| &ticket.effect),
                        Some(ProjectEffect::RestoreHistory {
                            scope: crate::HistoryRestoreScope::EntireProject,
                            ..
                        })
                    );
                if restoring_history {
                    // A History restore replaces every canonical document.
                    // Mounted and retained sessions are mutable working copies,
                    // so reusing even one would immediately paint the replaced
                    // project with its pre-restore prose. Discard all of them
                    // before reopening the restored workspace tabs below.
                    Self::teardown_editor_sessions(state);
                    state.editor_hosts.insert(
                        EditorPane::Primary,
                        crate::iced_editor_surface::EditorPaneSlot::state(
                            crate::iced_editor_surface::EditorCenterPaneState::Loading,
                        ),
                    );
                    state.editor_hosts.remove(EditorPane::Companion);
                } else {
                    Self::prune_deleted_document_sessions(state, snapshot.as_ref());
                }
                let snapshot = Arc::new(*snapshot);
                if let Some(project_ui) = state.project.project_ui.as_mut() {
                    project_ui.snapshot = Arc::clone(&snapshot);
                }
                let completed_research_import =
                    mutation.as_ref().and_then(|ticket| match &ticket.effect {
                        ProjectEffect::ImportResearch { nonce, .. } => Some(*nonce),
                        _ => None,
                    });
                if let Some(document) = restored_document
                    && let Err(error) = Self::remount_replaced_documents(
                        state,
                        snapshot.as_ref(),
                        &BTreeSet::from([document]),
                        self.appearance,
                    )
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.report_error(
                        "History",
                        format!("Could not refresh restored document in the editor: {error}"),
                    );
                }
                if let Some(workspace) = state.workspace.as_mut() {
                    let has_later_mutations = !state.project_mutations.queued.is_empty()
                        || !state.opaque_mutations.queued.is_empty();
                    if should_reconcile_refreshed_presentation(
                        mutation.as_ref(),
                        opaque_mutation,
                        has_later_mutations,
                    ) {
                        workspace.reconcile_snapshot(&snapshot);
                    }
                    workspace.update(ProjectMessage::SaveCompleted(
                        snapshot.project.revision.value(),
                    ));
                    if let Some(nonce) = completed_research_import {
                        workspace.complete_research_import(nonce, true);
                    }
                    if history_action.is_some() {
                        workspace.complete_history_workflow();
                        if workspace.modal().is_none() {
                            state.shell.dismiss_dialog();
                        }
                    }
                }
                if completed_research_import.is_some() {
                    let error = Self::queue_assistant_conversation(state).err();
                    if let (Some(workspace), Some(error)) = (state.workspace.as_mut(), error) {
                        workspace.set_assistant_history_error(Some(error));
                    }
                }
                let creating_hierarchy = matches!(
                    mutation.as_ref().map(|ticket| &ticket.effect),
                    Some(ProjectEffect::CreateHierarchy { .. })
                );
                let hierarchy_rename = creating_hierarchy
                    .then(|| {
                        state
                            .workspace
                            .as_ref()
                            .and_then(|workspace| workspace.hierarchy_rename())
                            .map(|(node_id, _)| node_id.to_owned())
                    })
                    .flatten();
                state.effect_executor = state
                    .project
                    .ports()
                    .cloned()
                    .map(|ports| NativeProjectEffectExecutor::new(ports, snapshot));
                if let Err(error) = Self::refresh_mounted_style_catalogs(state) {
                    self.status = Some(DesktopStatus::Error(format!(
                        "Could not refresh mounted styles: {error}"
                    )));
                }
                let mut reopen = Vec::new();
                let mut created_outline = None;
                if creating_hierarchy
                    && let Some(workspace) = state.workspace.as_mut()
                    && let Some((node_id, open)) = workspace.take_completed_hierarchy_creation()
                {
                    if open {
                        let effects = workspace.update(ProjectMessage::OpenHierarchyNode(node_id));
                        if let Some(document) = effects.iter().find_map(|effect| match effect {
                            ProjectEffect::OpenDocumentInPrimary(document)
                            | ProjectEffect::OpenDocumentInCompanion(document) => {
                                Some(document.clone())
                            }
                            _ => None,
                        }) {
                            state
                                .shell
                                .focus(crate::FocusTarget::EditorDocument(document));
                        }
                        reopen.extend(effects);
                    } else {
                        created_outline = Some(node_id.clone());
                        workspace.update(ProjectMessage::BeginOutlineField {
                            node_id,
                            field_id: None,
                        });
                    }
                }
                if let Some((origin_pane, scratch_id, document, title)) = created_draft {
                    if let Some(workspace) = state.workspace.as_mut() {
                        let pane = [EditorPane::Primary, EditorPane::Companion]
                            .into_iter()
                            .find(|pane| {
                                workspace
                                    .editor()
                                    .pane(*pane)
                                    .tabs()
                                    .iter()
                                    .any(|tab| tab.id() == scratch_id)
                            })
                            .unwrap_or(origin_pane);
                        workspace
                            .editor_mut()
                            .promote_scratch(&scratch_id, &document, &title);
                        workspace.remap_assistant_return_for_promotion(&scratch_id, &document);
                        if let Some(pending) = state.pending_assistant_navigation.as_mut()
                            && pending.draft == scratch_id
                        {
                            pending.draft = document.clone();
                        }
                        workspace.remap_promoted_close(&scratch_id, &document);
                        // Keep the initial input mounted until recovery owns it.
                        if ![EditorPane::Primary, EditorPane::Companion]
                            .into_iter()
                            .any(|pane| {
                                workspace.editor().pane(pane).active_document()
                                    == Some(document.as_str())
                            })
                        {
                            workspace
                                .editor_mut()
                                .update(crate::EditorMessage::ActivateTab {
                                    pane,
                                    document_id: document.clone(),
                                });
                        }
                        for pane in [EditorPane::Primary, EditorPane::Companion] {
                            if workspace.editor().pane(pane).active_document()
                                == Some(document.as_str())
                            {
                                reopen.push(match pane {
                                    EditorPane::Primary => {
                                        ProjectEffect::OpenDocumentInPrimary(document.clone())
                                    }
                                    EditorPane::Companion => {
                                        ProjectEffect::OpenDocumentInCompanion(document.clone())
                                    }
                                });
                            }
                        }
                    }
                    state
                        .shell
                        .focus(crate::FocusTarget::EditorDocument(document));
                } else if !creating_hierarchy
                    && restored_document.is_none()
                    && let Some(workspace) = state.workspace.as_ref()
                {
                    if let Some(document) = workspace
                        .editor()
                        .pane(EditorPane::Primary)
                        .active_document()
                        && workspace.editor().scratch(document).is_none()
                    {
                        reopen.push(ProjectEffect::OpenDocumentInPrimary(document.to_owned()));
                    }
                    if let Some(document) = workspace
                        .editor()
                        .pane(EditorPane::Companion)
                        .active_document()
                        && workspace.editor().scratch(document).is_none()
                    {
                        reopen.push(ProjectEffect::OpenDocumentInCompanion(document.to_owned()));
                    }
                }
                self.status = None;
                let reopen = Self::project_effect_tasks(
                    window,
                    state.effect_executor.clone(),
                    reopen,
                    state.workspace.as_deref(),
                );
                let refresh = if history_action.is_some()
                    || adopted_from_github
                        && state.shell.destination() == RibbonDestination::History
                {
                    match (state.service_feeds.as_ref(), state.workspace.as_mut()) {
                        (Some(feeds), Some(workspace)) => {
                            let ticket = workspace.begin_task(ProjectTask::LoadHistory);
                            let document = workspace
                                .history()
                                .active_document_filter()
                                .and_then(|document| stable_id_bytes(document).ok())
                                .map(parchmint_domain::DocumentId::from_bytes);
                            let job = feeds.history_list(None, HISTORY_PAGE_SIZE, document);
                            Task::perform(Self::run_service_job(job), move |result| {
                                Message::HistoryFinished {
                                    window,
                                    ticket,
                                    append: false,
                                    result,
                                }
                            })
                        }
                        (None, Some(workspace)) => {
                            let ticket = workspace.begin_task(ProjectTask::LoadHistory);
                            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                                ticket,
                                ProjectTaskPayload::Failed(
                                    "History could not be refreshed because its service feed is unavailable."
                                        .to_owned(),
                                ),
                            ));
                            Task::none()
                        }
                        _ => Task::none(),
                    }
                } else {
                    Task::none()
                };
                if hierarchy_rename.is_some()
                    && state.shell.destination() != RibbonDestination::Cards
                {
                    state.shell.layout_mut().set_explorer_visible(true);
                    state.shell.focus(crate::FocusTarget::Explorer);
                }
                let reveal_hierarchy_rename =
                    hierarchy_rename
                        .as_ref()
                        .map_or_else(Task::none, |node_id| {
                            crate::focus::reveal_text_input(
                                crate::iced_project_surface::explorer_scroll_id(),
                                crate::iced_project_surface::hierarchy_rename_input_id(node_id),
                            )
                        });
                let reveal_created_card = if state.shell.destination() == RibbonDestination::Cards
                    && let Some(node_id) =
                        created_outline.as_deref().or(hierarchy_rename.as_deref())
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    let reveal = reveal_outline_card(workspace, state.shell.layout(), node_id);
                    if created_outline.is_some() {
                        reveal.chain(iced::widget::operation::focus(
                            crate::HarnessTarget::InspectorSynopsis.id(),
                        ))
                    } else {
                        reveal
                    }
                } else {
                    Task::none()
                };
                state.pending_hierarchy_rename_focus = hierarchy_rename;
                let terminal = mutation.map_or_else(Task::none, |ticket| {
                    self.after_persistent_mutation_terminal(
                        window,
                        PersistentMutationTerminal::ProjectSucceeded(ticket),
                        None,
                    )
                });
                Task::batch([
                    reopen,
                    refresh,
                    reveal_hierarchy_rename,
                    reveal_created_card,
                    terminal,
                ])
            }
            Ok(ProjectEffectCompletion::LoadedCommentDocuments(snapshot)) => {
                let previously_loaded = state
                    .project
                    .project_ui
                    .as_ref()
                    .map(|ui| {
                        ui.snapshot
                            .documents
                            .iter()
                            .map(|document| document.document_id)
                            .collect::<BTreeSet<_>>()
                    })
                    .unwrap_or_default();
                Self::accept_hydrated_snapshot(state, *snapshot);
                if let Some(project_ui) = state.project.project_ui.as_ref()
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    for document in &project_ui.snapshot.documents {
                        if !previously_loaded.contains(&document.document_id) {
                            workspace.editor_mut().reconcile_document_comments(
                                &stable_id_string(document.document_id.as_bytes()),
                                &document.comments,
                            );
                        }
                    }
                }
                Task::none()
            }
            Ok(ProjectEffectCompletion::RefreshedSnapshot(snapshot)) => {
                let snapshot = *snapshot;
                let through_revision = snapshot.project.revision.value();
                Self::prune_deleted_document_sessions(state, &snapshot);
                if let Some(workspace) = state.workspace.as_mut() {
                    // Project mutations are optimistically reduced before
                    // their asynchronous command executes. Replacing the
                    // whole presentation here would erase later queued edits
                    // which have not reached the command lane yet.
                    let has_later_mutations = !state.project_mutations.queued.is_empty()
                        || !state.opaque_mutations.queued.is_empty();
                    if should_reconcile_refreshed_presentation(
                        mutation.as_ref(),
                        opaque_mutation,
                        has_later_mutations,
                    ) {
                        workspace.reconcile_snapshot(&snapshot);
                    }
                    workspace.update(ProjectMessage::MarkDirty(through_revision));
                }
                if let Some(project_ui) = state.project.project_ui.as_mut() {
                    project_ui.snapshot = Arc::new(snapshot);
                    state.effect_executor = Some(NativeProjectEffectExecutor::new(
                        project_ui.ports.clone(),
                        Arc::clone(&project_ui.snapshot),
                    ));
                }
                if let Err(error) = Self::refresh_mounted_style_catalogs(state) {
                    self.status = Some(DesktopStatus::Error(format!(
                        "Could not refresh mounted styles: {error}"
                    )));
                }
                let Some(ports) = state.project.ports().cloned() else {
                    let error = "Project mutation completed without a persistence port.".to_owned();
                    let terminal = mutation
                        .map(PersistentMutationTerminal::ProjectSaveFailed)
                        .or_else(|| {
                            opaque_mutation.map(PersistentMutationTerminal::OpaqueSaveFailed)
                        });
                    if let Some(terminal) = terminal {
                        return self.after_persistent_mutation_terminal(
                            window,
                            terminal,
                            Some(error),
                        );
                    }
                    self.status = Some(DesktopStatus::Error(error));
                    return Task::none();
                };
                state.autosave.save_in_flight = true;
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.update(ProjectMessage::StartSave(through_revision));
                }
                let purpose = mutation.map_or_else(
                    || opaque_mutation.map_or(SavePurpose::Untracked, SavePurpose::OpaqueMutation),
                    SavePurpose::ProjectMutation,
                );
                Self::save_task(window, ports, ProjectSaveKind::Structural, purpose)
            }
            Ok(ProjectEffectCompletion::TreePaste {
                snapshot,
                kind,
                created_roots,
            }) => {
                Self::prune_deleted_document_sessions(state, snapshot.as_ref());
                let snapshot = Arc::new(*snapshot);
                if let Some(project_ui) = state.project.project_ui.as_mut() {
                    project_ui.snapshot = Arc::clone(&snapshot);
                }
                if let Some(workspace) = state.workspace.as_mut() {
                    let has_later_mutations = !state.project_mutations.queued.is_empty()
                        || !state.opaque_mutations.queued.is_empty();
                    if should_reconcile_refreshed_presentation(
                        mutation.as_ref(),
                        opaque_mutation,
                        has_later_mutations,
                    ) {
                        workspace.reconcile_snapshot(&snapshot);
                    }
                    if !created_roots.is_empty() {
                        workspace.select_tree_roots(&created_roots);
                    }
                    workspace.complete_tree_paste(kind);
                    workspace.update(ProjectMessage::SaveCompleted(
                        snapshot.project.revision.value(),
                    ));
                }
                state.effect_executor = state
                    .project
                    .ports()
                    .cloned()
                    .map(|ports| NativeProjectEffectExecutor::new(ports, snapshot));
                if let Err(error) = Self::refresh_mounted_style_catalogs(state) {
                    self.status = Some(DesktopStatus::Error(format!(
                        "Could not refresh mounted styles: {error}"
                    )));
                } else {
                    self.status = Some(DesktopStatus::Info(match kind {
                        crate::TreeClipboardKind::Copy => "Project item pasted".to_owned(),
                        crate::TreeClipboardKind::Cut => "Project item moved".to_owned(),
                    }));
                }
                let terminal = mutation.map_or_else(Task::none, |ticket| {
                    self.after_persistent_mutation_terminal(
                        window,
                        PersistentMutationTerminal::ProjectSucceeded(ticket),
                        None,
                    )
                });
                if let Some(token) = opaque_mutation {
                    return self.after_persistent_mutation_terminal(
                        window,
                        PersistentMutationTerminal::OpaqueSucceeded(token),
                        None,
                    );
                }
                terminal
            }
            Ok(ProjectEffectCompletion::OpenDocuments {
                snapshot,
                documents,
            }) => {
                Self::accept_hydrated_snapshot(state, *snapshot);
                let mut spellcheck_tasks = Vec::new();
                for document in documents {
                    let pane = document.pane;
                    let mounted_document = document.load.document_id;
                    if let Err(error) =
                        Self::mount_resolved_document(state, document, self.appearance)
                    {
                        let pending = state
                            .workspace
                            .as_ref()
                            .and_then(|workspace| workspace.editor().pane(pane).active_document())
                            .map(str::to_owned);
                        if let Some(document) = pending
                            && let Some(attempt) = state.workspace.as_ref().and_then(|workspace| {
                                workspace.editor().draft_transfer_attempt(&document)
                            })
                        {
                            fail_draft_transfer(state, &document, attempt, true);
                            self.closing_windows.remove(&window);
                        }
                        state.editor_hosts.insert(
                            pane,
                            crate::iced_editor_surface::EditorPaneSlot::state(
                                crate::iced_editor_surface::EditorCenterPaneState::Error(
                                    error.clone(),
                                ),
                            ),
                        );
                        self.status = Some(DesktopStatus::Error(error));
                        break;
                    }
                    if state.mounted_documents.get(&pane) == Some(&mounted_document)
                        && let Some(workspace) = state.workspace.as_mut()
                    {
                        let current = workspace.editor().pane(pane);
                        if let Some(document) = current.active_document().map(str::to_owned)
                            && mount_matches_active_document(Some(&document), mounted_document)
                        {
                            let view = current.view();
                            let mount_generation = current.mount_generation();
                            let attempt = workspace.editor().draft_transfer_attempt(&document);
                            if workspace
                                .editor_mut()
                                .take_initial_prose(&document)
                                .is_some()
                                && let Some(attempt) = attempt
                            {
                                spellcheck_tasks.push(Task::done(Message::DraftMounted {
                                    window,
                                    pane,
                                    document,
                                    view,
                                    mount_generation,
                                    attempt,
                                }));
                            }
                        }
                    }
                    if let Some(view) = state
                        .editor_bindings
                        .get(&pane)
                        .map(MountedEditorBinding::view)
                        && let Ok(task) = Self::spellcheck_task(window, state, view)
                    {
                        spellcheck_tasks.push(task);
                    }
                }
                if matches!(
                    state.shell.focus_target(),
                    crate::FocusTarget::EditorDocument(_)
                ) && let Some(workspace) = state.workspace.as_ref()
                    && let Some(binding) = state
                        .editor_bindings
                        .get(&workspace.editor().focused_pane())
                    && let Err(error) = binding.restore_focus()
                {
                    self.status = Some(DesktopStatus::Error(error.to_string()));
                }
                Task::batch(spellcheck_tasks)
            }
            Ok(ProjectEffectCompletion::GlobalDictionaryWords(words)) => {
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.set_global_dictionary_words(words);
                }
                let views = state.workspace.as_ref().map(|workspace| {
                    [
                        workspace.editor().pane(EditorPane::Primary).view(),
                        workspace.editor().pane(EditorPane::Companion).view(),
                    ]
                });
                Task::batch(
                    views
                        .into_iter()
                        .flatten()
                        .filter_map(|view| Self::spellcheck_task(window, state, view).ok())
                        .collect::<Vec<_>>(),
                )
            }
            Ok(ProjectEffectCompletion::ApplyAppearance(snapshot)) => {
                self.appearance = snapshot.appearance;
                self.status = None;
                Task::none()
            }
            Ok(ProjectEffectCompletion::SavedThrough(revision)) => {
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.update(ProjectMessage::SaveCompleted(revision));
                }
                Self::workspace_persist_task(window, state)
            }
            Ok(ProjectEffectCompletion::FocusRecoveredEditor) => {
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace
                        .editor_mut()
                        .update(crate::EditorMessage::FocusPane(EditorPane::Primary));
                }
                if let Some(binding) = state.editor_bindings.get(&EditorPane::Primary)
                    && let Err(error) = binding.update(
                        parchmint_editor_iced::MountedEditorMessage::Focus(0_u64.into()),
                    )
                {
                    self.status = Some(DesktopStatus::Error(error.to_string()));
                }
                Task::none()
            }
            Ok(ProjectEffectCompletion::NavigateSearch {
                snapshot,
                document,
                range,
            }) => {
                if !state.workspace.as_ref().is_some_and(|workspace| {
                    mount_matches_active_document(
                        workspace.editor().pane(document.pane).active_document(),
                        document.load.document_id,
                    )
                }) {
                    return Task::none();
                }
                Self::accept_hydrated_snapshot(state, *snapshot);
                if let Err(error) = Self::mount_resolved_document(state, document, self.appearance)
                {
                    self.status = Some(DesktopStatus::Error(error));
                    return Task::none();
                }
                let Some(binding) = state.editor_bindings.get(&EditorPane::Primary) else {
                    self.status = Some(DesktopStatus::Error(
                        "search navigation did not mount an editor".into(),
                    ));
                    return Task::none();
                };
                let Some(adapter) = state.project.editor_adapter() else {
                    self.status = Some(DesktopStatus::Error(
                        "project editor adapter is unavailable".into(),
                    ));
                    return Task::none();
                };
                let revision = match adapter.revision(binding.session()) {
                    Ok(revision) => revision,
                    Err(error) => {
                        self.status = Some(DesktopStatus::Error(error.to_string()));
                        return Task::none();
                    }
                };
                let result = adapter.execute(
                    binding.session(),
                    EditorCommandOrigin::new(binding.view()),
                    AdapterEditorCommand::new(
                        revision,
                        EditorCommandKind::SetSelection {
                            selection: EditorSelection::new(
                                range.start().into(),
                                range.end().into(),
                            ),
                        },
                    ),
                );
                if let Err(error) = result {
                    self.status = Some(DesktopStatus::Error(error.to_string()));
                } else if let Err(error) = binding.refresh() {
                    self.status = Some(DesktopStatus::Error(error.to_string()));
                } else {
                    self.status = None;
                }
                Task::none()
            }
            Ok(ProjectEffectCompletion::NavigateAssistantPassage {
                snapshot,
                document,
                range,
                source,
                mount_generation,
                interaction_generation,
            }) => {
                if state.assistant_interaction_generation != interaction_generation
                    || !state.workspace.as_ref().is_some_and(|workspace| {
                        workspace.editor().pane(document.pane).mount_generation()
                            == mount_generation
                            && mount_matches_active_document(
                                workspace.editor().pane(document.pane).active_document(),
                                document.load.document_id,
                            )
                    })
                {
                    return Task::none();
                }
                Self::accept_hydrated_snapshot(state, *snapshot);
                if let Err(error) = Self::mount_resolved_document(state, document, self.appearance)
                {
                    self.status = Some(DesktopStatus::Error(error));
                    return Task::none();
                }
                let Some(binding) = state.editor_bindings.get(&EditorPane::Primary) else {
                    return Task::none();
                };
                let Some(adapter) = state.project.editor_adapter() else {
                    return Task::none();
                };
                let session = binding.session();
                let result = (|| {
                    let revision = adapter
                        .revision(session.clone())
                        .map_err(|error| error.to_string())?;
                    if revision.value() != source.document_revision {
                        return Err(
                            "This passage has changed since the assistant request.".to_owned()
                        );
                    }
                    let projection = iced::futures::executor::block_on(
                        adapter.project(session.clone(), revision),
                    )
                    .map_err(|error| error.to_string())?;
                    if !assistant_passage_matches(projection.semantic(), range, &source.text) {
                        return Err(
                            "This passage no longer matches the assistant's source.".to_owned()
                        );
                    }
                    adapter
                        .execute(
                            session.clone(),
                            EditorCommandOrigin::new(binding.view()),
                            AdapterEditorCommand::new(
                                revision,
                                EditorCommandKind::SetSelection {
                                    selection: EditorSelection::new(
                                        range.start().into(),
                                        range.end().into(),
                                    ),
                                },
                            ),
                        )
                        .map_err(|error| error.to_string())?;
                    binding.refresh().map_err(|error| error.to_string())?;
                    binding
                        .reveal_position(range.start().into())
                        .map_err(|error| error.to_string())?;
                    binding.restore_focus().map_err(|error| error.to_string())?;
                    adapter
                        .view_snapshot(session, binding.view())
                        .map(|snapshot| snapshot.presentation.pixel_scroll_y)
                        .map_err(|error| error.to_string())
                })();
                match result {
                    Ok(offset) => {
                        if let Some(workspace) = state.workspace.as_mut() {
                            workspace
                                .editor_mut()
                                .set_scroll_offset(EditorPane::Primary, offset);
                        }
                        self.status = None;
                    }
                    Err(error) => self.status = Some(DesktopStatus::Error(error)),
                }
                Task::none()
            }
            Ok(ProjectEffectCompletion::ReturnToWriting {
                snapshot,
                document,
                session,
                revision,
                selection,
                scroll_y,
                mount_generation,
                interaction_generation,
            }) => {
                if state.assistant_interaction_generation != interaction_generation
                    || !state.workspace.as_ref().is_some_and(|workspace| {
                        workspace.editor().pane(document.pane).mount_generation()
                            == mount_generation
                            && mount_matches_active_document(
                                workspace.editor().pane(document.pane).active_document(),
                                document.load.document_id,
                            )
                    })
                {
                    return Task::none();
                }
                Self::accept_hydrated_snapshot(state, *snapshot);
                if let Err(error) = Self::mount_resolved_document(state, document, self.appearance)
                {
                    self.status = Some(DesktopStatus::Error(error));
                    return Task::none();
                }
                let Some(binding) = state.editor_bindings.get(&EditorPane::Primary) else {
                    return Task::none();
                };
                let Some(adapter) = state.project.editor_adapter() else {
                    return Task::none();
                };
                let current_session = binding.session();
                let result = (|| {
                    let current_revision = adapter
                        .revision(current_session.clone())
                        .map_err(|error| error.to_string())?;
                    if current_session != session || current_revision != revision {
                        binding.restore_focus().map_err(|error| error.to_string())?;
                        return Ok(None);
                    }
                    adapter
                        .execute(
                            current_session.clone(),
                            EditorCommandOrigin::new(binding.view()),
                            AdapterEditorCommand::new(
                                current_revision,
                                EditorCommandKind::SetSelection { selection },
                            ),
                        )
                        .map_err(|error| error.to_string())?;
                    binding.refresh().map_err(|error| error.to_string())?;
                    binding.restore_focus().map_err(|error| error.to_string())?;
                    let presentation = adapter
                        .view_snapshot(current_session.clone(), binding.view())
                        .map_err(|error| error.to_string())?
                        .presentation;
                    if scroll_y.is_finite() {
                        binding
                            .update(parchmint_editor_iced::MountedEditorMessage::Scroll {
                                delta_y: scroll_y.max(0.0) - presentation.pixel_scroll_y,
                                viewport: presentation.viewport,
                            })
                            .map_err(|error| error.to_string())?;
                    }
                    let offset = adapter
                        .view_snapshot(current_session, binding.view())
                        .map_err(|error| error.to_string())?
                        .presentation
                        .pixel_scroll_y;
                    Ok::<_, String>(Some(offset))
                })();
                match result {
                    Ok(offset) => {
                        if let Some(workspace) = state.workspace.as_mut() {
                            if let Some(offset) = offset {
                                workspace
                                    .editor_mut()
                                    .set_scroll_offset(EditorPane::Primary, offset);
                            }
                            workspace.clear_assistant_return();
                        }
                        self.status = offset
                            .is_none()
                            .then(|| DesktopStatus::Info("Writing position changed".into()));
                        Self::workspace_persist_task(window, state)
                    }
                    Err(error) => {
                        self.status = Some(DesktopStatus::Error(error));
                        Task::none()
                    }
                }
            }
            Err(ProjectRuntimeError::ResearchNotStarted(error)) => {
                if let Some(workspace) = state.workspace.as_mut()
                    && let Some(ProjectEffect::ImportResearch { nonce, .. }) =
                        mutation.as_ref().map(|ticket| &ticket.effect)
                {
                    workspace.fail_research_import_before_mutation(*nonce, error);
                }
                if let Err(error) = Self::queue_assistant_conversation(state)
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.set_assistant_history_error(Some(error));
                }
                let terminal = mutation.map(PersistentMutationTerminal::ProjectDiscarded);
                terminal.map_or_else(Task::none, |terminal| {
                    self.after_persistent_mutation_terminal(window, terminal, None)
                })
            }
            Err(ProjectRuntimeError::StaleSession { .. }) => {
                if history_action.is_some()
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.fail_history_workflow("This project is no longer open.".to_owned());
                }
                if state.autosave.close_after_save {
                    state.autosave.close_after_save = false;
                    self.closing_windows.remove(&window);
                }
                let terminal = mutation
                    .map(PersistentMutationTerminal::ProjectDiscarded)
                    .or_else(|| opaque_mutation.map(PersistentMutationTerminal::OpaqueDiscarded));
                terminal.map_or_else(Task::none, |terminal| {
                    self.after_persistent_mutation_terminal(window, terminal, None)
                })
            }
            Err(error) => {
                let error = error.user_message();
                if let Some(workspace) = state.workspace.as_mut() {
                    if history_action.is_some() {
                        workspace.fail_history_workflow(error.clone());
                    } else {
                        workspace.report_error("project", error.clone());
                    }
                }
                let terminal = mutation
                    .map(PersistentMutationTerminal::ProjectEffectFailed)
                    .or_else(|| opaque_mutation.map(PersistentMutationTerminal::OpaqueFailed));
                if let Some(terminal) = terminal {
                    self.after_persistent_mutation_terminal(window, terminal, Some(error))
                } else {
                    self.status = Some(DesktopStatus::Error(error));
                    Task::none()
                }
            }
        }
    }

    fn record_failed_project_mutation(
        state: &mut NativeProjectState,
        mut ticket: ProjectMutationTicket,
    ) {
        if let Some(commit) = ticket.synopsis_commit.as_ref() {
            state.synopsis_commits.finish(commit, false);
            let latest = state.synopsis_commits.retain_latest_failed(commit);
            ticket.effect = ProjectEffect::CommitSynopsis {
                node_id: latest.node_id.clone(),
                synopsis: latest.synopsis.clone(),
            };
            ticket.synopsis_commit = Some(latest);
        }
        state.project_mutations.fail_effect(ticket);
    }

    fn refresh_mounted_style_catalogs(state: &NativeProjectState) -> Result<(), String> {
        let Some(project_ui) = state.project.project_ui.as_ref() else {
            return Ok(());
        };
        let Some(adapter) = state.project.editor_adapter() else {
            return Ok(());
        };
        let styles = StyleCatalogProjection::new(project_ui.snapshot.project.styles.clone());
        let mut refreshed = Vec::new();
        for binding in state.editor_bindings.values() {
            let session = binding.session();
            if refreshed.contains(&session) {
                continue;
            }
            adapter
                .set_style_catalog(session.clone(), styles.clone())
                .map_err(|error| error.to_string())?;
            refreshed.push(session);
        }
        Ok(())
    }

    fn capture_assistant_return(
        state: &NativeProjectState,
    ) -> Option<crate::project_workspace::AssistantReturnLocation> {
        use crate::project_workspace::AssistantReturnLocation;
        let workspace = state.workspace.as_ref()?;
        let tab_id = workspace
            .editor()
            .pane(EditorPane::Primary)
            .active_document()?
            .to_owned();
        if workspace.editor().scratch(&tab_id).is_some() {
            return Some(AssistantReturnLocation::Scratch { tab_id });
        }
        let binding = state.editor_bindings.get(&EditorPane::Primary)?;
        let document = *state.mounted_documents.get(&EditorPane::Primary)?;
        if !mount_matches_active_document(Some(&tab_id), document) {
            return None;
        }
        let adapter = state.project.editor_adapter()?;
        let session = binding.session();
        let revision = adapter.revision(session.clone()).ok()?;
        let selection = adapter.selection(session.clone(), binding.view()).ok()?;
        let scroll_y = adapter
            .view_snapshot(session.clone(), binding.view())
            .ok()?
            .presentation
            .pixel_scroll_y;
        Some(AssistantReturnLocation::Document {
            tab_id,
            document,
            session,
            revision,
            selection,
            scroll_y,
        })
    }

    fn return_to_writing_task(
        window: window::Id,
        state: &mut NativeProjectState,
        interaction_generation: u64,
    ) -> Task<Message> {
        use crate::project_workspace::AssistantReturnLocation;
        let Some(location) = state
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.assistant_return().cloned())
        else {
            return Task::none();
        };
        let tab_id = location.tab_id().to_owned();
        let Some(workspace) = state.workspace.as_mut() else {
            return Task::none();
        };
        if !workspace
            .editor()
            .pane(EditorPane::Primary)
            .tabs()
            .iter()
            .any(|tab| tab.id() == tab_id)
        {
            workspace.clear_assistant_return();
            return Task::none();
        }
        state.shell.select_destination(RibbonDestination::Editor);
        state
            .shell
            .focus(crate::FocusTarget::EditorDocument(tab_id.clone()));
        match location {
            AssistantReturnLocation::Scratch { .. } => {
                let still_scratch = workspace.editor().scratch(&tab_id).is_some();
                let effects = workspace
                    .editor_mut()
                    .update(crate::EditorMessage::ActivateTab {
                        pane: EditorPane::Primary,
                        document_id: tab_id.clone(),
                    });
                workspace.clear_assistant_return();
                Task::batch([
                    Self::editor_effect_tasks(window, state, effects),
                    Self::workspace_persist_task(window, state),
                    if still_scratch {
                        iced::widget::operation::focus(iced::widget::Id::from(format!(
                            "scratch-editor-{tab_id}"
                        )))
                    } else {
                        Task::none()
                    },
                ])
            }
            AssistantReturnLocation::Document {
                document,
                session,
                revision,
                selection,
                scroll_y,
                ..
            } => {
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::ActivateTab {
                        pane: EditorPane::Primary,
                        document_id: tab_id.clone(),
                    });
                let mount_generation = workspace
                    .editor()
                    .pane(EditorPane::Primary)
                    .mount_generation();
                let effect = ProjectEffect::ReturnToWriting {
                    document_id: tab_id,
                    session,
                    revision,
                    selection,
                    scroll_y,
                    mount_generation,
                    interaction_generation,
                };
                // The bookmark's document identity must agree with its tab.
                if !mount_matches_active_document(
                    workspace
                        .editor()
                        .pane(EditorPane::Primary)
                        .active_document(),
                    document,
                ) {
                    workspace.clear_assistant_return();
                    return Task::none();
                }
                Task::batch([
                    Self::project_effect_tasks(
                        window,
                        state.effect_executor.clone(),
                        vec![effect],
                        state.workspace.as_deref(),
                    ),
                    Self::workspace_persist_task(window, state),
                ])
            }
        }
    }

    fn sync_live_editor_revisions(state: &mut NativeProjectState) {
        let Some(adapter) = state.project.editor_adapter() else {
            return;
        };
        let mut revisions = BTreeMap::new();
        for (document, session) in &state.retained_editor_sessions {
            if let Ok(revision) = adapter.revision(session.clone()) {
                revisions.insert(*document, revision.value());
            }
        }
        for (pane, document) in &state.mounted_documents {
            if let Some(binding) = state.editor_bindings.get(pane)
                && let Ok(revision) = adapter.revision(binding.session())
            {
                revisions.insert(*document, revision.value());
            }
        }
        if let Some(workspace) = state.workspace.as_mut() {
            for (document, revision) in revisions {
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::SetDocumentRevision {
                        document_id: stable_id_string(document.as_bytes()),
                        revision,
                    });
            }
        }
    }

    fn accept_hydrated_snapshot(state: &mut NativeProjectState, mut snapshot: ProjectSnapshot) {
        if let Some(current) = state.project.project_ui.as_ref().map(|ui| &ui.snapshot) {
            // Loading a chapter is a read, not a project mutation. Its captured
            // outline and summaries may predate a save or an optimistic rename.
            let loaded_documents = std::mem::take(&mut snapshot.documents);
            snapshot = current.as_ref().clone();
            for loaded in loaded_documents {
                let same_frontier = snapshot
                    .document_summaries
                    .iter()
                    .find(|summary| summary.document_id == loaded.document_id)
                    .is_some_and(|summary| summary.revision == loaded.revision);
                if same_frontier
                    && !snapshot
                        .documents
                        .iter()
                        .any(|candidate| candidate.document_id == loaded.document_id)
                {
                    snapshot.documents.push(loaded);
                }
            }
        }
        let snapshot = Arc::new(snapshot);
        if let Some(project_ui) = state.project.project_ui.as_mut() {
            project_ui.snapshot = Arc::clone(&snapshot);
        }
        // Do not reconcile presentation here: that would replace live titles,
        // comments, word counts, and pending hierarchy changes with saved data.
        state.effect_executor = state
            .effect_executor
            .as_ref()
            .map(|executor| executor.refreshed(Arc::clone(&snapshot)))
            .or_else(|| {
                state
                    .project
                    .ports()
                    .cloned()
                    .map(|ports| NativeProjectEffectExecutor::new(ports, snapshot))
            });
    }

    fn finish_editor_effect(
        &mut self,
        window: window::Id,
        mutation: Option<OpaqueMutationToken>,
        draft_mount: Option<(String, u64)>,
        result: Result<EditorEffectCompletion, ProjectRuntimeError>,
    ) -> Task<Message> {
        match result {
            Ok(EditorEffectCompletion::ProjectMutation(completion)) => {
                let project = self.finish_project_effect(window, None, mutation, Ok(completion));
                let refresh = self
                    .windows
                    .get_mut(&window)
                    .and_then(|native| match native {
                        NativeWindow::Project(state) => state
                            .refresh_spellcheck_view
                            .take()
                            .and_then(|view| Self::spellcheck_task(window, state, view).ok()),
                        NativeWindow::Launcher => None,
                    })
                    .unwrap_or_else(Task::none);
                Task::batch([project, refresh])
            }
            Ok(EditorEffectCompletion::Noop) => Task::none(),
            Ok(EditorEffectCompletion::GlobalDictionaryUpdated) => {
                self.status = None;
                let refresh = self
                    .windows
                    .get_mut(&window)
                    .and_then(|native| match native {
                        NativeWindow::Project(state) => state
                            .refresh_spellcheck_view
                            .take()
                            .and_then(|view| Self::spellcheck_task(window, state, view).ok()),
                        NativeWindow::Launcher => None,
                    })
                    .unwrap_or_else(Task::none);
                let terminal = mutation.map_or_else(Task::none, |token| {
                    self.after_persistent_mutation_terminal(
                        window,
                        PersistentMutationTerminal::OpaqueSucceeded(token),
                        None,
                    )
                });
                Task::batch([refresh, terminal])
            }
            Ok(EditorEffectCompletion::SavedThrough(revision)) => {
                let mut continue_close = false;
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    state.autosave.save_in_flight = false;
                    continue_close = state.autosave.close_after_save;
                    state.autosave.close_after_save = false;
                    workspace.update(ProjectMessage::SaveCompleted(revision));
                }
                self.status = None;
                if continue_close {
                    self.continue_close_window(window)
                } else {
                    Task::none()
                }
            }
            Ok(EditorEffectCompletion::Intent(intent)) => {
                let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
                    return Task::none();
                };
                let draft_pane = match (&intent, draft_mount.as_ref()) {
                    (EditorRuntimeIntent::Mount { pane, load, .. }, Some((document, _)))
                        if stable_id_string(load.document_id.as_bytes()) == *document =>
                    {
                        Some(*pane)
                    }
                    _ => None,
                };
                if let EditorRuntimeIntent::Mount {
                    pane,
                    load,
                    snapshot,
                    ..
                } = &intent
                {
                    let active_document = state
                        .workspace
                        .as_ref()
                        .and_then(|workspace| workspace.editor().pane(*pane).active_document());
                    if !mount_matches_active_document(active_document, load.document_id) {
                        // Mount work runs asynchronously. A later tab activation
                        // may have superseded this completion, so it must not
                        // hydrate its snapshot or replace the retained host.
                        return Task::none();
                    }
                    Self::accept_hydrated_snapshot(state, snapshot.as_ref().clone());
                }
                let spellcheck_view = editor_intent_view(&intent);
                let comment_threads_changed = matches!(
                    &intent,
                    EditorRuntimeIntent::Command { command, .. } if updates_comment_threads(command)
                );
                match Self::apply_editor_intent(state, intent, self.appearance) {
                    Ok(Some((session, revision))) => {
                        let Some(workspace) = state.workspace.as_mut() else {
                            return Task::none();
                        };
                        if comment_threads_changed
                            && let Some(adapter) = state.project.editor_adapter()
                            && let Ok(projection) = iced::futures::executor::block_on(
                                adapter.project(session.clone(), revision),
                            )
                        {
                            workspace.editor_mut().reconcile_document_comments(
                                &stable_id_string(projection.document_id().as_bytes()),
                                projection.comments(),
                            );
                        }
                        workspace.update(ProjectMessage::MarkEditorDirty);
                        state.autosave.mark_dirty(session, revision, Instant::now());
                        let spellcheck = spellcheck_view
                            .map(|view| Self::spellcheck_task(window, state, view))
                            .transpose()
                            .unwrap_or_else(|error| {
                                self.status = Some(DesktopStatus::Error(error));
                                None
                            })
                            .unwrap_or_else(Task::none);
                        return spellcheck;
                    }
                    Ok(None) => {
                        if let (Some(pane), Some((document, attempt)), Some(workspace)) =
                            (draft_pane, draft_mount.as_ref(), state.workspace.as_mut())
                        {
                            let current = workspace.editor().pane(pane);
                            let view = current.view();
                            let mount_generation = current.mount_generation();
                            if workspace
                                .editor_mut()
                                .take_initial_prose(document)
                                .is_some()
                            {
                                return Task::done(Message::DraftMounted {
                                    window,
                                    pane,
                                    document: document.to_owned(),
                                    view,
                                    mount_generation,
                                    attempt: *attempt,
                                });
                            }
                        }
                    }
                    Err(error) => {
                        if let Some((document, attempt)) = draft_mount.as_ref() {
                            fail_draft_transfer(state, document, *attempt, true);
                            self.closing_windows.remove(&window);
                        }
                        self.status = Some(DesktopStatus::Error(error));
                    }
                }
                Task::none()
            }
            Err(ProjectRuntimeError::StaleSession { .. }) => {
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                    && state.autosave.close_after_save
                {
                    state.autosave.close_after_save = false;
                    self.closing_windows.remove(&window);
                }
                mutation.map_or_else(Task::none, |token| {
                    self.after_persistent_mutation_terminal(
                        window,
                        PersistentMutationTerminal::OpaqueDiscarded(token),
                        None,
                    )
                })
            }
            Err(error) => {
                let error = format!("Editor action could not complete: {error}");
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
                    && let Some(workspace) = state.workspace.as_mut()
                {
                    workspace.report_error("editor", error.clone());
                }
                if let Some(token) = mutation {
                    return self.after_persistent_mutation_terminal(
                        window,
                        PersistentMutationTerminal::OpaqueFailed(token),
                        Some(error),
                    );
                }
                self.status = Some(DesktopStatus::Error(error));
                Task::none()
            }
        }
    }

    fn mount_resolved_document(
        state: &mut NativeProjectState,
        document: ResolvedDocumentMount,
        appearance: ResolvedAppearance,
    ) -> Result<(), String> {
        if !state.workspace.as_ref().is_some_and(|workspace| {
            mount_matches_active_document(
                workspace.editor().pane(document.pane).active_document(),
                document.load.document_id,
            )
        }) {
            return Ok(());
        }
        let view = state
            .workspace
            .as_ref()
            .ok_or_else(|| "project workspace is unavailable".to_owned())?
            .editor()
            .pane(document.pane)
            .view();
        Self::mount_editor_load(state, document.pane, view, document.load, appearance)
    }

    /// Refreshes every retained Canvas sharing `session` after its adapter
    /// frame has already been advanced. A document shown in split panes now
    /// redraws in both places without running the expensive layout step twice.
    fn refresh_shared_editor_hosts(
        bindings: &BTreeMap<EditorPane, MountedEditorBinding>,
        session: &parchmint_editor_api::SharedEditorSession,
    ) -> Result<(), String> {
        for binding in bindings.values() {
            if binding.session() == *session {
                binding
                    .refresh_after_shared_frame()
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn restored_workspace_effects(
        state: &mut NativeProjectState,
    ) -> Result<Vec<ProjectEffect>, String> {
        // Workspace preferences and recovery may finish in either order. Open
        // the chosen tabs only after recovery has established their document state.
        if state.workspace.as_ref().is_some_and(|workspace| {
            matches!(
                workspace.content_state(),
                crate::ContentState::Loading | crate::ContentState::Recovery
            )
        }) {
            return Ok(Vec::new());
        }
        let targets = [EditorPane::Primary, EditorPane::Companion].map(|pane| {
            let document = state
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.editor().pane(pane).active_document())
                .map(str::to_owned);
            (pane, document)
        });
        let mut effects = Vec::new();
        for (pane, document) in targets {
            let Some(document) = document else {
                if let Some(binding) = state.editor_bindings.remove(&pane) {
                    if let Some(previous_document) = state.mounted_documents.remove(&pane) {
                        state
                            .retained_editor_sessions
                            .insert(previous_document, binding.session());
                    }
                    binding.detach().map_err(|error| error.to_string())?;
                }
                state.editor_hosts.remove(pane);
                continue;
            };
            let document_id = stable_id_bytes(&document)
                .map(parchmint_domain::DocumentId::from_bytes)
                .map_err(|error| error.to_string())?;
            if state.mounted_documents.get(&pane) == Some(&document_id) {
                continue;
            }
            effects.push(restored_document_effect(pane, document));
        }
        Ok(effects)
    }

    fn mount_editor_load(
        state: &mut NativeProjectState,
        pane: EditorPane,
        view: parchmint_editor_api::ViewId,
        load: CanonicalDocumentLoad,
        appearance: ResolvedAppearance,
    ) -> Result<(), String> {
        // An older hydration can finish after History has restored this same
        // identity. Mount the authoritative revision, never its stale body.
        let load = match state.project.project_ui.as_ref() {
            Some(project) => current_document_load(&project.snapshot, load)?,
            None => load,
        };
        let scroll_offset = state
            .workspace
            .as_ref()
            .map(|workspace| workspace.editor().pane(pane).scroll_offset())
            .unwrap_or_default();
        let adapter = state
            .project
            .editor_adapter()
            .cloned()
            .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
        let document_id = load.document_id;
        let shared = state
            .mounted_documents
            .iter()
            .find(|(mounted_pane, mounted)| **mounted_pane != pane && **mounted == document_id)
            .and_then(|(mounted_pane, _)| state.editor_bindings.get(mounted_pane))
            .map(MountedEditorBinding::session);
        if let Some(binding) = state.editor_bindings.remove(&pane) {
            if let Some(previous_document) = state.mounted_documents.remove(&pane) {
                state
                    .retained_editor_sessions
                    .insert(previous_document, binding.session());
            }
            binding.detach().map_err(|error| error.to_string())?;
        }
        let session =
            mount_session_for_document(shared, &state.retained_editor_sessions, document_id, load);
        let viewport = EditorViewport::new(720.0, 520.0)
            .expect("native editor viewport constants must be positive");
        let theme = ParchMintTheme::new(appearance).editor_theme();
        let binding = MountedEditorBinding::mount(
            adapter.as_ref(),
            MountedEditorBindingConfig::new(session, state.project.window, view, viewport, theme),
        )
        .map_err(|error| error.to_string())?;
        binding
            .restore_scroll(viewport, scroll_offset)
            .map_err(|error| error.to_string())?;
        state.editor_hosts.insert(
            pane,
            crate::iced_editor_surface::EditorPaneSlot::mounted(binding.host().clone()),
        );
        let active_style = binding.active_style().map_err(|error| error.to_string())?;
        let mounted_session = binding.session();
        let mounted_revision = adapter
            .revision(mounted_session.clone())
            .map_err(|error| error.to_string())?;
        let projection = iced::futures::executor::block_on(
            adapter.project(mounted_session.clone(), mounted_revision),
        )
        .map_err(|error| error.to_string())?;
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.editor_mut().reconcile_document_comments(
                &stable_id_string(document_id.as_bytes()),
                projection.comments(),
            );
        }
        state
            .autosave
            .projected_sessions
            .entry(mounted_session)
            .or_insert(mounted_revision);
        state.editor_bindings.insert(pane, binding);
        state.mounted_documents.insert(pane, document_id);
        if let Some(style_name) = state
            .project
            .project_ui
            .as_ref()
            .and_then(|project| project.snapshot.project.styles.get(active_style))
            .map(|style| style.display_name.clone())
            && let Some(workspace) = state.workspace.as_mut()
        {
            workspace
                .editor_mut()
                .update(crate::EditorMessage::SetActiveParagraphStyle(style_name));
        }
        Self::prune_durable_unmounted_sessions(state);
        Ok(())
    }

    /// A global replacement mutates canonical document state atomically. Any
    /// mounted editor session for an affected document must then be reopened
    /// from that canonical body, otherwise its retained Canvas keeps showing
    /// the pre-replacement draft.
    fn remount_replaced_documents(
        state: &mut NativeProjectState,
        snapshot: &ProjectSnapshot,
        replaced_documents: &BTreeSet<parchmint_domain::DocumentId>,
        appearance: ResolvedAppearance,
    ) -> Result<(), String> {
        if replaced_documents.is_empty() {
            return Ok(());
        }
        let panes = state
            .mounted_documents
            .iter()
            .filter_map(|(pane, document)| {
                replaced_documents
                    .contains(document)
                    .then_some((*pane, *document))
            })
            .collect::<Vec<_>>();
        let mut sessions = BTreeSet::new();
        for document in replaced_documents {
            if let Some(session) = state.retained_editor_sessions.remove(document) {
                sessions.insert(session);
            }
        }
        for (pane, _) in &panes {
            state.mounted_documents.remove(pane);
            state.editor_hosts.remove(*pane);
            if let Some(binding) = state.editor_bindings.remove(pane) {
                sessions.insert(binding.session());
                binding.detach().map_err(|error| error.to_string())?;
            }
        }
        for session in sessions {
            state.autosave.dirty_sessions.remove(&session);
            state.autosave.projected_sessions.remove(&session);
            if let Some(adapter) = state.project.editor_adapter() {
                iced::futures::executor::block_on(adapter.close(session));
            }
        }

        for (pane, document) in panes {
            let view = state
                .workspace
                .as_ref()
                .ok_or_else(|| "project workspace is unavailable".to_owned())?
                .editor()
                .pane(pane)
                .view();
            let load = canonical_load(snapshot, document).map_err(|error| error.to_string())?;
            Self::mount_editor_load(state, pane, view, load, appearance)?;
        }
        Ok(())
    }

    fn apply_editor_intent(
        state: &mut NativeProjectState,
        intent: EditorRuntimeIntent,
        appearance: ResolvedAppearance,
    ) -> Result<Option<(parchmint_editor_api::SharedEditorSession, EditorRevision)>, String> {
        match intent {
            EditorRuntimeIntent::Command { view, command } => {
                Self::apply_editor_command(state, view, command)
            }
            EditorRuntimeIntent::Mount {
                pane,
                view,
                load,
                snapshot: _,
            } => {
                Self::mount_editor_load(state, pane, view, load, appearance)?;
                Ok(None)
            }
            EditorRuntimeIntent::Unmount { pane, view } => {
                if let Some(binding) = state.editor_bindings.remove(&pane) {
                    if binding.view() != view {
                        return Err("editor unmount view does not match the mounted pane".into());
                    }
                    if let Some(previous_document) = state.mounted_documents.remove(&pane) {
                        state
                            .retained_editor_sessions
                            .insert(previous_document, binding.session());
                    }
                    binding.detach().map_err(|error| error.to_string())?;
                }
                if pane == EditorPane::Primary {
                    state.editor_hosts.insert(
                        pane,
                        crate::iced_editor_surface::EditorPaneSlot::state(
                            crate::iced_editor_surface::EditorCenterPaneState::Empty,
                        ),
                    );
                } else {
                    state.editor_hosts.remove(pane);
                }
                Ok(None)
            }
            EditorRuntimeIntent::SetSearchDecorations {
                view,
                mut decorations,
                active,
            } => {
                if let Some(active) = active {
                    decorations.push(active);
                }
                let binding = state
                    .editor_bindings
                    .values()
                    .find(|binding| binding.view() == view)
                    .ok_or_else(|| "search decorations target an unmounted view".to_owned())?;
                state
                    .project
                    .editor_adapter()
                    .ok_or_else(|| "project editor adapter is unavailable".to_owned())?
                    .set_search_decorations(binding.session(), view, decorations)
                    .map_err(|error| error.to_string())?;
                Ok(None)
            }
            EditorRuntimeIntent::SetSpellcheckDecorations { view, decorations } => {
                let binding = state
                    .editor_bindings
                    .values()
                    .find(|binding| binding.view() == view)
                    .ok_or_else(|| "spellcheck decorations target an unmounted view".to_owned())?;
                state
                    .project
                    .editor_adapter()
                    .ok_or_else(|| "project editor adapter is unavailable".to_owned())?
                    .set_spellcheck_decorations(binding.session(), view, decorations)
                    .map_err(|error| error.to_string())?;
                binding.refresh().map_err(|error| error.to_string())?;
                Ok(None)
            }
            EditorRuntimeIntent::NavigateCommentAnchor {
                view,
                comment,
                highlight,
            } => {
                let binding = state
                    .editor_bindings
                    .values()
                    .find(|binding| binding.view() == view)
                    .ok_or_else(|| "comment navigation targets an unmounted view".to_owned())?;
                let adapter = state
                    .project
                    .editor_adapter()
                    .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
                let revision = adapter
                    .revision(binding.session())
                    .map_err(|error| error.to_string())?;
                let projection =
                    iced::futures::executor::block_on(adapter.project(binding.session(), revision))
                        .map_err(|error| error.to_string())?;
                let Some(thread) = projection
                    .comments()
                    .iter()
                    .find(|thread| thread.id == comment)
                else {
                    // A delayed click can outlive deletion of its thread.
                    return Ok(None);
                };
                let CanonicalCommentAnchor::Text {
                    range,
                    orphaned: false,
                    ..
                } = thread.anchor
                else {
                    return Ok(None);
                };
                adapter
                    .execute(
                        binding.session(),
                        EditorCommandOrigin::new(view),
                        AdapterEditorCommand::new(
                            revision,
                            EditorCommandKind::SetSelection { selection: range },
                        ),
                    )
                    .map_err(|error| error.to_string())?;
                adapter
                    .set_active_comment_decoration(
                        binding.session(),
                        view,
                        highlight.then_some(comment),
                    )
                    .map_err(|error| error.to_string())?;
                binding.refresh().map_err(|error| error.to_string())?;
                Ok(None)
            }
            EditorRuntimeIntent::ShowSpellingMenu(menu) => {
                if state.pending_spelling_menu.is_none() {
                    return Err("spelling menu has no live word anchor".to_owned());
                }
                state.spelling_menu = Some(menu);
                state.suppress_next_context_menu_dismissal = true;
                Ok(None)
            }
            EditorRuntimeIntent::RestoreFocus { view } => {
                let binding = state
                    .editor_bindings
                    .values()
                    .find(|binding| binding.view() == view)
                    .ok_or_else(|| "focus restoration targets an unmounted view".to_owned())?;
                binding.restore_focus().map_err(|error| error.to_string())?;
                Ok(None)
            }
        }
    }

    fn apply_editor_command(
        state: &mut NativeProjectState,
        view: parchmint_editor_api::ViewId,
        command: crate::EditorCommand,
    ) -> Result<Option<(parchmint_editor_api::SharedEditorSession, EditorRevision)>, String> {
        if state.history_restore_is_busy() {
            return Ok(None);
        }
        let prior_revision = state
            .editor_bindings
            .values()
            .find(|binding| binding.view() == view)
            .and_then(|binding| {
                let session = binding.session();
                state
                    .project
                    .editor_adapter()?
                    .revision(session.clone())
                    .ok()
                    .map(|revision| (session, revision))
            });
        let result = Self::execute_editor_command(state, view, command);
        Self::sync_live_editor_revisions(state);
        // A layout or presentation failure can happen after the document
        // transaction succeeds. Keep that accepted revision on the save and
        // recovery frontier even when the action reports an error.
        if result.is_err()
            && let Some((session, before)) = prior_revision
            && let Some(adapter) = state.project.editor_adapter()
            && let Ok(revision) = adapter.revision(session.clone())
            && revision > before
        {
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::MarkEditorDirty);
            }
            state.autosave.mark_dirty(session, revision, Instant::now());
        }
        result
    }

    fn execute_editor_command(
        state: &mut NativeProjectState,
        view: parchmint_editor_api::ViewId,
        command: crate::EditorCommand,
    ) -> Result<Option<(parchmint_editor_api::SharedEditorSession, EditorRevision)>, String> {
        let binding = state
            .editor_bindings
            .values()
            .find(|binding| binding.view() == view)
            .ok_or_else(|| "editor command targets an unmounted view".to_owned())?;
        let session = binding.session();
        if let Some(workspace) = state.workspace.as_ref()
            && let Some(pane) = [EditorPane::Primary, EditorPane::Companion]
                .into_iter()
                .find(|pane| workspace.editor().pane(*pane).view() == view)
            && state.mounted_documents.get(&pane).is_some_and(|document| {
                !mount_matches_active_document(
                    workspace.editor().pane(pane).active_document(),
                    *document,
                )
            })
        {
            return Err(
                "The selected document is still opening. Try the action once it is ready.".into(),
            );
        }
        let adapter = state
            .project
            .editor_adapter()
            .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
        let before = adapter
            .revision(session.clone())
            .map_err(|error| error.to_string())?;
        let selection = adapter
            .selection(session.clone(), view)
            .map_err(|error| error.to_string())?;

        let execute = |kind| {
            let revision = adapter
                .revision(session.clone())
                .map_err(|error| error.to_string())?;
            adapter
                .execute(
                    session.clone(),
                    EditorCommandOrigin::new(view),
                    AdapterEditorCommand::new(revision, kind),
                )
                .map_err(|error| error.to_string())
        };

        match command {
            crate::EditorCommand::SetInlineFont(font) => {
                execute(EditorCommandKind::SetInlineFont {
                    range: selection,
                    font,
                })?;
            }
            crate::EditorCommand::SetParagraphFormat(format) => {
                execute(EditorCommandKind::SetParagraphFormat {
                    range: selection,
                    format,
                })?;
            }
            crate::EditorCommand::ApplyParagraphStyle(style) => {
                let style = state
                    .project
                    .project_ui
                    .as_ref()
                    .and_then(|project| {
                        project
                            .snapshot
                            .project
                            .styles
                            .iter()
                            .find(|definition| definition.display_name == style)
                    })
                    .map(|definition| definition.id)
                    .ok_or_else(|| format!("unknown paragraph style {style}"))?;
                execute(EditorCommandKind::ApplyParagraphStyle {
                    range: selection,
                    style,
                })?;
            }
            crate::EditorCommand::ToggleBold => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::Bold,
                })?;
            }
            crate::EditorCommand::ToggleItalic => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::Italic,
                })?;
            }
            crate::EditorCommand::ToggleUnderline => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::Underline,
                })?;
            }
            crate::EditorCommand::ToggleStrikethrough => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::Strikethrough,
                })?;
            }
            crate::EditorCommand::ToggleSmallCaps => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::SmallCaps,
                })?;
            }
            crate::EditorCommand::ToggleSuperscript => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::Superscript,
                })?;
            }
            crate::EditorCommand::ToggleSubscript => {
                execute(EditorCommandKind::ToggleInlineMark {
                    range: selection,
                    mark: InlineMarkKind::Subscript,
                })?;
            }
            crate::EditorCommand::SetLink { target } => {
                execute(set_link_command(selection, target))?;
            }
            crate::EditorCommand::ToggleBulletedList => {
                execute(EditorCommandKind::ToggleBlockFormat {
                    range: selection,
                    format: BlockFormatKind::BulletedList,
                })?;
            }
            crate::EditorCommand::ToggleNumberedList => {
                execute(EditorCommandKind::ToggleBlockFormat {
                    range: selection,
                    format: BlockFormatKind::NumberedList,
                })?;
            }
            crate::EditorCommand::ToggleBlockQuote => {
                execute(EditorCommandKind::ToggleBlockFormat {
                    range: selection,
                    format: BlockFormatKind::BlockQuote,
                })?;
            }
            crate::EditorCommand::InsertSceneBreak => {
                execute(EditorCommandKind::InsertAtomicBlock {
                    selection: EditorSelection::new(selection.end(), selection.end()),
                    kind: AtomicBlockKind::SceneBreak,
                })?;
            }
            crate::EditorCommand::InsertPageBreak => {
                execute(EditorCommandKind::InsertAtomicBlock {
                    selection: EditorSelection::new(selection.end(), selection.end()),
                    kind: AtomicBlockKind::PageBreak,
                })?;
            }
            crate::EditorCommand::CreateComment {
                body,
                document_level,
                anchor,
            } => {
                let selection = if let Some((observed, captured)) = anchor {
                    if observed != before {
                        return Err("The document changed while you were writing the note. Your draft is retained; select its text again before adding it.".into());
                    }
                    captured
                } else {
                    selection
                };
                let document = state
                    .mounted_documents
                    .iter()
                    .find_map(|(pane, document)| {
                        state
                            .editor_bindings
                            .get(pane)
                            .is_some_and(|candidate| candidate.view() == view)
                            .then_some(*document)
                    })
                    .ok_or_else(|| "comment target document is unavailable".to_owned())?;
                let thread = unique_comment_id(state, document, before, 0, &[]);
                let message = unique_comment_id(state, document, before, 1, &[thread]);
                let anchor = if document_level {
                    CanonicalCommentAnchor::Document {
                        unknown_fields: BTreeMap::new(),
                    }
                } else {
                    CanonicalCommentAnchor::Text {
                        block: BlockId::from_bytes(*document.as_bytes()),
                        range: selection,
                        quote: String::new(),
                        context_before: String::new(),
                        context_after: String::new(),
                        orphaned: false,
                        unknown_fields: BTreeMap::new(),
                    }
                };
                execute(EditorCommandKind::CreateComment {
                    comment: CanonicalComment {
                        id: thread,
                        messages: vec![CanonicalCommentMessage {
                            id: message,
                            body,
                            unknown_fields: BTreeMap::new(),
                        }],
                        resolved: false,
                        anchor,
                        unknown_fields: BTreeMap::new(),
                    },
                })?;
            }
            crate::EditorCommand::ReplyToComment { thread_id, body } => {
                let thread = parse_comment_id(&thread_id)?;
                let document = state
                    .mounted_documents
                    .iter()
                    .find_map(|(pane, document)| {
                        state
                            .editor_bindings
                            .get(pane)
                            .is_some_and(|candidate| candidate.view() == view)
                            .then_some(*document)
                    })
                    .ok_or_else(|| "comment target document is unavailable".to_owned())?;
                execute(EditorCommandKind::ReplyToComment {
                    thread,
                    message: CanonicalCommentMessage {
                        id: unique_comment_id(state, document, before, 2, &[thread]),
                        body,
                        unknown_fields: BTreeMap::new(),
                    },
                })?;
            }
            crate::EditorCommand::SetCommentResolved {
                thread_id,
                resolved,
            } => execute(EditorCommandKind::SetCommentResolved {
                thread: parse_comment_id(&thread_id)?,
                resolved,
            })?,
            crate::EditorCommand::DeleteCommentThread { thread_id } => {
                execute(EditorCommandKind::DeleteCommentThread {
                    thread: parse_comment_id(&thread_id)?,
                })?
            }
            crate::EditorCommand::DeleteCommentMessage {
                thread_id,
                message_id,
            } => execute(EditorCommandKind::DeleteCommentMessage {
                thread: parse_comment_id(&thread_id)?,
                message: parse_comment_id(&message_id)?,
            })?,
            crate::EditorCommand::EditCommentMessage {
                thread_id,
                message_id,
                body,
            } => execute(EditorCommandKind::EditCommentMessage {
                thread: parse_comment_id(&thread_id)?,
                message: parse_comment_id(&message_id)?,
                body,
            })?,
            crate::EditorCommand::ReattachComment { thread_id } => {
                execute(EditorCommandKind::ReattachComment {
                    thread: parse_comment_id(&thread_id)?,
                    range: selection,
                })?
            }
            crate::EditorCommand::ConvertCommentToDocument { thread_id } => {
                execute(EditorCommandKind::ConvertCommentToDocument {
                    thread: parse_comment_id(&thread_id)?,
                })?
            }
            crate::EditorCommand::Undo => execute(EditorCommandKind::Undo)?,
            crate::EditorCommand::Redo => execute(EditorCommandKind::Redo)?,
            crate::EditorCommand::NavigateFindMatch { range } => {
                execute(EditorCommandKind::SetSelection {
                    selection: EditorSelection::new(range.start().into(), range.end().into()),
                })?;
            }
            crate::EditorCommand::ReplaceActiveFindMatch { replacement }
            | crate::EditorCommand::ReplaceSpelling { replacement, .. } => {
                execute(EditorCommandKind::ReplaceRange {
                    range: selection,
                    text: replacement,
                })?
            }
            crate::EditorCommand::ReplaceAllFindMatches { replacement } => {
                let mut matches = state
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.editor().local_search(view).matches().to_vec())
                    .unwrap_or_default();
                matches.reverse();
                for range in matches {
                    execute(EditorCommandKind::ReplaceRange {
                        range: EditorSelection::new(range.start().into(), range.end().into()),
                        text: replacement.clone(),
                    })?;
                }
            }
        }
        binding.refresh().map_err(|error| error.to_string())?;
        let revision = adapter
            .revision(session.clone())
            .map_err(|error| error.to_string())?;
        Ok((revision != before).then_some((session, revision)))
    }

    fn project_state_sessions(
        state: &NativeProjectState,
    ) -> Result<Vec<SharedEditorSession>, String> {
        Ok(deduplicated_editor_sessions(
            state
                .editor_bindings
                .values()
                .map(MountedEditorBinding::session),
            state.retained_editor_sessions.values().cloned(),
        ))
    }

    fn projection_plans(state: &NativeProjectState) -> Result<Vec<EditorProjectionPlan>, String> {
        let sessions = Self::project_state_sessions(state)?;
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let adapter = state
            .project
            .editor_adapter()
            .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
        editor_projection_plans(adapter, sessions, &state.autosave.projected_sessions)
    }

    fn persist_projection(
        ports: &ProjectUiPorts,
        adapter: &EditorIcedAdapter,
        plan: &EditorProjectionPlan,
    ) -> Result<(), String> {
        let projection =
            iced::futures::executor::block_on(adapter.project(plan.session.clone(), plan.revision))
                .map_err(|error| error.to_string())?;
        let access = ports.access().map_err(|error| error.to_string())?;
        access
            .persistence(|persistence| persistence.persist_editor_projection(projection))
            .map_err(|error| error.to_string())?
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn persist_native_projection(
        ports: &ProjectUiPorts,
        adapter: &EditorIcedAdapter,
        plan: &EditorProjectionPlan,
    ) -> NativeTaskResult<()> {
        let projection =
            iced::futures::executor::block_on(adapter.project(plan.session.clone(), plan.revision))
                .map_err(|error| {
                    NativeTaskOutcome::failed(
                        "autosave project",
                        "editor-projection",
                        error.to_string(),
                    )
                })?;
        let access = ports
            .access()
            .map_err(|_| NativeTaskOutcome::StaleSession)?;
        access
            .persistence(|persistence| persistence.persist_editor_projection(projection))
            .map_err(|_| NativeTaskOutcome::StaleSession)?
            .map(|_| ())
            .map_err(|error| NativeTaskOutcome::from_persistence_error("autosave project", error))
    }

    fn autosave_task(
        window: window::Id,
        ports: ProjectUiPorts,
        adapter: Arc<EditorIcedAdapter>,
        plans: Vec<EditorProjectionPlan>,
        ticket: AutosaveTicket,
        kind: ProjectSaveKind,
    ) -> Task<Message> {
        let session = ports.session();
        Task::perform(
            Self::run_native_blocking_operation("autosave project", move || {
                Ok(run_projection_sequence(
                    &plans,
                    |plan| Self::persist_native_projection(&ports, adapter.as_ref(), plan),
                    || {
                        let access = ports
                            .access()
                            .map_err(|_| NativeTaskOutcome::StaleSession)?;
                        let save = access
                            .persistence(|persistence| persistence.request_save_if_changed(kind))
                            .map_err(|_| NativeTaskOutcome::StaleSession)?
                            .map_err(|error| {
                                NativeTaskOutcome::from_persistence_error("autosave project", error)
                            })?;
                        let saved_revision = match save {
                            Some((handle, _)) => Some(
                                access
                                    .persistence(|persistence| persistence.await_save(handle))
                                    .map_err(|_| NativeTaskOutcome::StaleSession)?
                                    .map_err(|error| {
                                        NativeTaskOutcome::from_persistence_error(
                                            "autosave project",
                                            error,
                                        )
                                    })?
                                    .written
                                    .project_revision
                                    .value(),
                            ),
                            // Explicit Save and autosave are both successful
                            // when the captured project is already durable.
                            None => None,
                        };
                        let snapshot = access
                            .snapshot(|query| query.snapshot())
                            .map_err(|_| NativeTaskOutcome::StaleSession)?
                            .map_err(|error| {
                                NativeTaskOutcome::failed(
                                    "autosave project",
                                    "snapshot",
                                    error.to_string(),
                                )
                            })?;
                        Ok(AutosaveCompletion {
                            saved_revision: saved_revision
                                .unwrap_or_else(|| snapshot.project.revision.value()),
                            snapshot,
                        })
                    },
                ))
            }),
            move |result| Message::EditorProjectionPersisted {
                window,
                session,
                ticket: ticket.clone(),
                result,
            },
        )
    }

    fn recovery_projection_task(
        window: window::Id,
        ports: ProjectUiPorts,
        adapter: Arc<EditorIcedAdapter>,
        plans: Vec<EditorProjectionPlan>,
    ) -> Task<Message> {
        let session = ports.session();
        Task::perform(
            Self::run_native_blocking_operation("record recovery", move || {
                Ok(run_projection_sequence(
                    &plans,
                    |plan| Self::persist_native_projection(&ports, adapter.as_ref(), plan),
                    || Ok(()),
                ))
            }),
            move |result| Message::RecoveryProjectionPersisted {
                window,
                session,
                result,
            },
        )
    }

    fn accept_persistence_snapshot(state: &mut NativeProjectState, snapshot: ProjectSnapshot) {
        let is_current = state
            .project
            .project_ui
            .as_ref()
            .is_none_or(|project| snapshot_covers(&snapshot, project.snapshot.as_ref()));
        if !is_current {
            return;
        }
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.accept_persisted_revision(snapshot.project.revision.value());
        }
        let snapshot = Arc::new(snapshot);
        if let Some(project_ui) = state.project.project_ui.as_mut() {
            project_ui.snapshot = Arc::clone(&snapshot);
            state.effect_executor = state
                .effect_executor
                .as_ref()
                .map(|executor| executor.refreshed(Arc::clone(&snapshot)))
                .or_else(|| {
                    Some(NativeProjectEffectExecutor::new(
                        project_ui.ports.clone(),
                        Arc::clone(&snapshot),
                    ))
                });
        }
        // The workspace owns live editor and Synopsis drafts. Persistence
        // refreshes the authoritative service snapshot only; reconciling the
        // asynchronous result here could replace newer user presentation.
    }

    fn save_task(
        window: window::Id,
        ports: ProjectUiPorts,
        kind: ProjectSaveKind,
        purpose: SavePurpose,
    ) -> Task<Message> {
        let session = ports.session();
        Task::perform(
            Self::run_native_blocking_operation("save project", move || {
                let access = ports
                    .access()
                    .map_err(|_| NativeTaskOutcome::StaleSession)?;
                let save = access
                    .persistence(|persistence| persistence.request_save_if_changed(kind))
                    .map_err(|_| NativeTaskOutcome::StaleSession)?
                    .map_err(|error| {
                        NativeTaskOutcome::from_persistence_error("save project", error)
                    })?;
                match save {
                    Some((handle, _)) => access
                        .persistence(|persistence| persistence.await_save(handle))
                        .map_err(|_| NativeTaskOutcome::StaleSession)?
                        .map_err(|error| {
                            NativeTaskOutcome::from_persistence_error("save project", error)
                        })
                        .map(|saved| saved.written.project_revision.value()),
                    None => access
                        .snapshot(|query| query.snapshot())
                        .map_err(|_| NativeTaskOutcome::StaleSession)?
                        .map_err(|error| {
                            NativeTaskOutcome::failed("save project", "snapshot", error.to_string())
                        })
                        .map(|snapshot| snapshot.project.revision.value()),
                }
            }),
            move |result| Message::SaveFinished {
                window,
                session,
                purpose: purpose.clone(),
                result,
            },
        )
    }

    fn workspace_load_task(
        window: window::Id,
        ports: ProjectUiPorts,
        project: parchmint_domain::ProjectId,
    ) -> Task<Message> {
        Task::perform(
            async move {
                let access = ports.access().map_err(|error| error.to_string())?;
                access
                    .workspace_state_service()
                    .map_err(|error| error.to_string())?
                    .load(ProjectIdentity::new(project))
                    .await
                    .map_err(|error| error.to_string())
            },
            move |result| Message::WorkspaceLoaded { window, result },
        )
    }

    fn workspace_persist_task(_window: window::Id, state: &NativeProjectState) -> Task<Message> {
        let Some(project_ui) = state.project.project_ui.as_ref() else {
            return Task::none();
        };
        let Some(workspace) = state.workspace.as_ref() else {
            return Task::none();
        };
        let ports = project_ui.ports.clone();
        let project = project_ui.snapshot.project.id;
        let snapshot =
            workspace.workspace_snapshot(state.shell.layout(), state.shell.destination());
        Task::perform(
            async move {
                let access = ports.access().map_err(|error| error.to_string())?;
                access
                    .workspace_state_service()
                    .map_err(|error| error.to_string())?
                    .save(ProjectIdentity::new(project), &snapshot)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
            |result| Message::WorkspacePersisted { result },
        )
    }

    /// Captures the visible mounted block and runs the offline service on a
    /// worker. The completion carries the exact editor revision and a locally
    /// monotonic generation so an old result cannot repaint a newer document.
    fn spellcheck_task(
        window: window::Id,
        state: &mut NativeProjectState,
        view: ViewId,
    ) -> Result<Task<Message>, String> {
        let binding = state
            .editor_bindings
            .values()
            .find(|binding| binding.view() == view)
            .ok_or_else(|| "spellcheck targets an unmounted editor".to_owned())?;
        let adapter = state
            .project
            .editor_adapter()
            .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
        let session = binding.session();
        let Some(context) = adapter
            .text_context(session.clone(), view, 4096)
            .map_err(|error| error.to_string())?
        else {
            return Ok(Task::none());
        };
        let revision = context.revision;
        let document_id = *state
            .mounted_documents
            .iter()
            .find_map(|(pane, document)| {
                state
                    .editor_bindings
                    .get(pane)
                    .is_some_and(|mounted| mounted.view() == view)
                    .then_some(document)
            })
            .ok_or_else(|| "spellcheck mounted document is unavailable".to_owned())?;
        state.next_spellcheck_generation = state.next_spellcheck_generation.saturating_add(1);
        let generation = state.next_spellcheck_generation;
        state.spellcheck_generation.insert(view, generation);
        let project_dictionary = state
            .project
            .project_ui
            .as_ref()
            .map(|project| DictionaryRevision::from(project.snapshot.project.revision.value()))
            .unwrap_or_default();
        let project_id = state
            .project
            .project_ui
            .as_ref()
            .map(|project| project.snapshot.project.id)
            .ok_or_else(|| "project spellcheck identity is unavailable".to_owned())?;
        let request = SpellcheckRequest {
            language: LanguageId::EnUs,
            document_id,
            project_id,
            document_revision: revision,
            blocks: vec![RevisionedTextRange {
                block_id: context.block_id,
                range: context.range,
                text: context.text,
            }],
            project_dictionary,
            global_dictionary: DictionaryRevision::default(),
            generation: SpellcheckGeneration::from(generation),
            priority: SpellcheckPriority::Visible,
        };
        let ticket = NativeSpellcheckTicket {
            view,
            editor_session: session,
            document_id,
            revision,
            generation,
            request: request.clone(),
        };
        let ports = state
            .project
            .ports()
            .cloned()
            .ok_or_else(|| "project spellcheck port is unavailable".to_owned())?;
        Ok(Task::perform(
            Self::run_blocking_operation("spellcheck visible text", move || {
                let access = ports.access().map_err(|error| error.to_string())?;
                let project_reload = access
                    .spellcheck(|spellcheck| {
                        spellcheck.reload_project_dictionary(project_id, request.project_dictionary)
                    })
                    .map_err(|error| error.to_string())?;
                iced::futures::executor::block_on(project_reload)
                    .map_err(|error| error.to_string())?;
                let global_reload = access
                    .spellcheck(|spellcheck| {
                        spellcheck.reload_global_dictionary(request.global_dictionary)
                    })
                    .map_err(|error| error.to_string())?;
                iced::futures::executor::block_on(global_reload)
                    .map_err(|error| error.to_string())?;
                let operation = access
                    .spellcheck(|spellcheck| spellcheck.check(request))
                    .map_err(|error| error.to_string())?;
                let mut stream = iced::futures::executor::block_on(operation)
                    .map_err(|error| error.to_string())?;
                // Cancellation and supersession intentionally end the stream.
                Ok(stream.next())
            }),
            move |result| Message::SpellcheckFinished {
                window,
                ticket,
                result,
            },
        ))
    }

    fn finish_spellcheck(
        &mut self,
        window: window::Id,
        ticket: NativeSpellcheckTicket,
        result: Result<Option<SpellcheckResult>, String>,
    ) -> Task<Message> {
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            return Task::none();
        };
        if state.spellcheck_generation.get(&ticket.view) != Some(&ticket.generation) {
            return Task::none();
        }
        let Some(binding) = state
            .editor_bindings
            .values()
            .find(|binding| binding.view() == ticket.view)
        else {
            return Task::none();
        };
        if binding.session() != ticket.editor_session
            || state
                .project
                .editor_adapter()
                .and_then(|adapter| adapter.revision(binding.session()).ok())
                != Some(ticket.revision)
        {
            return Task::none();
        }
        if state.mounted_documents.iter().find_map(|(pane, document)| {
            state
                .editor_bindings
                .get(pane)
                .is_some_and(|mounted| mounted.view() == ticket.view)
                .then_some(*document)
        }) != Some(ticket.document_id)
        {
            return Task::none();
        }
        let result = match result {
            Ok(Some(result)) if ticket.request.accepts(&result) => result,
            Ok(_) => return Task::none(),
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                return Task::none();
            }
        };
        let mut issues = result
            .issues
            .into_iter()
            .map(|issue| {
                let mut suggestions = issue.suggestions;
                suggestions.sort_by_key(|suggestion| suggestion.rank);
                NativeSpellingIssue {
                    word: issue.word,
                    range: issue.range,
                    suggestions: suggestions
                        .into_iter()
                        .map(|suggestion| suggestion.word)
                        .collect(),
                }
            })
            .collect::<Vec<_>>();
        issues.sort_by_key(|issue| issue.range.start());
        let decorations: Vec<SpellingDecoration> = issues
            .iter()
            .map(|issue| {
                SpellingDecoration::new(
                    issue.word.clone(),
                    crate::FindMatch::new(issue.range.start().value(), issue.range.end().value()),
                )
            })
            .collect();
        // Spellcheck ranges belong to the shared document session, while the
        // adapter retains decorations per visible view. Mirror one accepted
        // result into every pane showing that document so the companion never
        // displays stale or unrelated underlines.
        let shared_views = state
            .editor_bindings
            .values()
            .filter(|binding| binding.session() == ticket.editor_session)
            .map(MountedEditorBinding::view)
            .collect::<Vec<_>>();
        let Some(workspace) = state.workspace.as_mut() else {
            return Task::none();
        };
        let mut effects = Vec::new();
        for view in shared_views {
            state.spelling_issues.insert(view, issues.clone());
            effects.extend(workspace.editor_mut().update(
                crate::EditorMessage::SetSpellingDecorations {
                    view,
                    decorations: decorations.clone(),
                },
            ));
        }
        self.status = None;
        Self::editor_effect_tasks(window, state, effects)
    }

    fn launch_worker<T, F, D>(operation: &'static str, work: F, deliver: D) -> Result<(), String>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
        D: FnOnce(T) -> bool + Send + 'static,
    {
        worker_pool::submit(move || {
            #[cfg(feature = "diagnostics")]
            let activity = diagnostics::blocking_worker(operation);
            let result = work();
            let delivered = deliver(result);
            #[cfg(feature = "diagnostics")]
            activity.complete(if delivered {
                diagnostics::WorkerDelivery::Accepted
            } else {
                diagnostics::WorkerDelivery::Dropped
            });
            #[cfg(not(feature = "diagnostics"))]
            let _ = delivered;
        })
        .map_err(|error| worker_launch_failure(operation, &error))
    }

    async fn run_service_job<T: Send + 'static>(job: BlockingServiceJob<T>) -> NativeTaskResult<T> {
        let operation = job.operation();
        let (sender, receiver) = iced::futures::channel::oneshot::channel();
        Self::launch_worker(
            operation,
            move || {
                job.run()
                    .map_err(|error| NativeTaskOutcome::from_service_error(operation, error))
            },
            move |result| sender.send(result).is_ok(),
        )
        .map_err(|error| NativeTaskOutcome::failed(operation, "worker-launch", error))?;
        receiver.await.map_err(|_| {
            NativeTaskOutcome::failed(
                operation,
                "worker-communication",
                "project service worker stopped without a result",
            )
        })?
    }

    async fn run_blocking_operation<T, F>(
        operation_name: &'static str,
        operation: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, String> + Send + 'static,
    {
        let (sender, receiver) = iced::futures::channel::oneshot::channel();
        Self::launch_worker(operation_name, operation, move |result| {
            sender.send(result).is_ok()
        })?;
        receiver
            .await
            .map_err(|_| format!("{operation_name} worker stopped without a result"))?
    }

    fn create_assistant_note(
        state: &mut NativeProjectState,
        origin: &crate::project_workspace::AssistantNoteOrigin,
        body: &str,
    ) -> Result<String, String> {
        let binding = state
            .editor_bindings
            .get(&EditorPane::Primary)
            .filter(|binding| binding.view() == origin.view && binding.session() == origin.session)
            .ok_or_else(|| {
                "The original document is no longer open; the proposed note is retained.".to_owned()
            })?;
        if state.mounted_documents.get(&EditorPane::Primary) != Some(&origin.document)
            || !state.workspace.as_ref().is_some_and(|workspace| {
                mount_matches_active_document(
                    workspace
                        .editor()
                        .pane(EditorPane::Primary)
                        .active_document(),
                    origin.document,
                )
            })
        {
            return Err("The original document changed; the proposed note is retained.".into());
        }
        let adapter = state
            .project
            .editor_adapter()
            .ok_or_else(|| "The editor is unavailable.".to_owned())?;
        if adapter
            .revision(binding.session())
            .map_err(|_| "The editor is unavailable.".to_owned())?
            != origin.revision
        {
            return Err("The document changed; select the passage again before creating this note. The proposed note is retained.".into());
        }
        let id = unique_comment_id(state, origin.document, origin.revision, 0, &[]);
        let change = Self::apply_editor_command(
            state,
            origin.view,
            crate::EditorCommand::CreateComment {
                body: body.to_owned(),
                document_level: origin.selection.is_collapsed(),
                anchor: Some((origin.revision, origin.selection)),
            },
        )?
        .ok_or_else(|| {
            "The note could not be created; the proposed note is retained.".to_owned()
        })?;
        state
            .autosave
            .mark_dirty(change.0.clone(), change.1, Instant::now());
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.update(ProjectMessage::MarkEditorDirty);
            if let Some(adapter) = state.project.editor_adapter()
                && let Ok(projection) =
                    iced::futures::executor::block_on(adapter.project(change.0, change.1))
            {
                workspace.editor_mut().reconcile_document_comments(
                    &stable_id_string(origin.document.as_bytes()),
                    projection.comments(),
                );
            }
        }
        Ok(stable_id_string(id.as_bytes()))
    }

    fn queue_assistant_conversation(state: &mut NativeProjectState) -> Result<(), String> {
        let Some(workspace) = state.workspace.as_ref() else {
            state.assistant_history_debounce.queued();
            return Ok(());
        };
        if !workspace.assistant_history_touched() {
            state.assistant_history_debounce.queued();
            return Ok(());
        }
        let Some(ports) = state.project.ports() else {
            state.assistant_history_debounce.queued();
            return Ok(());
        };
        state.assistant_history_debounce.flush(|| {
            let snapshot = workspace.assistant_conversation_snapshot();
            let access = ports.access().map_err(|error| error.to_string())?;
            access
                .assistant(|assistant| {
                    assistant.map(|service| service.queue_conversation(snapshot))
                })
                .map_err(|error| error.to_string())?
                .transpose()
        })?;
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.set_assistant_history_check_pending(true);
        }
        Ok(())
    }

    fn apply_assistant_edit(
        window: window::Id,
        state: &mut NativeProjectState,
        conversation_id: &str,
    ) -> Task<Message> {
        use crate::AssistantDockTab;
        let proposal = state.workspace.as_ref().and_then(|workspace| {
            let thread = workspace.assistant_thread(AssistantDockTab::Check)?;
            (thread.id == conversation_id && thread.pending.is_none())
                .then(|| thread.edit_proposal.clone())
                .flatten()
        });
        let Some(proposal) = proposal else {
            return Task::none();
        };
        let validated = (|| -> Result<_, String> {
            let workspace = state
                .workspace
                .as_ref()
                .ok_or("The project is unavailable.")?;
            if !workspace.check_edit_is_current(conversation_id, &proposal.origin) {
                return Err("The source or project context changed. Run the check again.".into());
            }
            let binding = state
                .editor_bindings
                .get(&EditorPane::Primary)
                .ok_or("Open the target passage before applying this edit.")?;
            let session = binding.session();
            if proposal.origin.session.as_ref() != Some(&session)
                || state.mounted_documents.get(&EditorPane::Primary)
                    != Some(&proposal.target.document)
                || !mount_matches_active_document(
                    workspace
                        .editor()
                        .pane(EditorPane::Primary)
                        .active_document(),
                    proposal.target.document,
                )
            {
                return Err(
                    "The original editor session is no longer open. Run the check again.".into(),
                );
            }
            let adapter = state
                .project
                .editor_adapter()
                .cloned()
                .ok_or("The editor is unavailable.")?;
            let revision = adapter
                .revision(session.clone())
                .map_err(|error| error.to_string())?;
            if revision.value() != proposal.target.revision {
                return Err("The document changed. Run the check again.".into());
            }
            let projection =
                iced::futures::executor::block_on(adapter.project(session.clone(), revision))
                    .map_err(|_| "Could not verify the current passage.")?;
            let start =
                usize::try_from(proposal.target.start).map_err(|_| "The passage is invalid.")?;
            let length = usize::try_from(
                proposal
                    .target
                    .end
                    .checked_sub(proposal.target.start)
                    .ok_or("The passage is invalid.")?,
            )
            .map_err(|_| "The passage is invalid.")?;
            if !projection
                .semantic()
                .plain_text()
                .chars()
                .skip(start)
                .take(length)
                .eq(proposal.target.original.chars())
            {
                return Err("The passage changed. Run the check again.".into());
            }
            Ok((adapter, session, binding.view(), revision))
        })();
        let (adapter, session, view, revision) = match validated {
            Ok(values) => values,
            Err(error) => {
                if let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                    workspace.assistant_thread_by_id_mut(AssistantDockTab::Check, conversation_id)
                }) {
                    thread.error = Some(error);
                }
                return Task::none();
            }
        };
        let result = adapter.execute(
            session.clone(),
            EditorCommandOrigin::new(view),
            AdapterEditorCommand::new(
                revision,
                EditorCommandKind::ReplaceRangeWithSemanticText {
                    range: EditorSelection::new(
                        proposal.target.start.into(),
                        proposal.target.end.into(),
                    ),
                    text: proposal.replacement,
                    marks: Vec::new(),
                },
            ),
        );
        let current = adapter.revision(session.clone());
        // Retain the preview only when the adapter confirms execution failed
        // without advancing the document. An ambiguous operation is never replayed.
        let consumed =
            result.is_ok() || current.as_ref().ok().is_none_or(|after| *after > revision);
        if consumed
            && let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                workspace.assistant_thread_by_id_mut(AssistantDockTab::Check, conversation_id)
            })
        {
            thread.edit_proposal = None;
        }
        if let Ok(after) = current.as_ref()
            && *after > revision
        {
            state
                .autosave
                .mark_dirty(session.clone(), *after, Instant::now());
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::MarkEditorDirty);
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::SetDocumentRevision {
                        document_id: stable_id_string(proposal.target.document.as_bytes()),
                        revision: after.value(),
                    });
            }
            state
                .pending_spellchecks
                .insert(view, Instant::now() + Duration::from_millis(400));
        } else if current.is_err() {
            state.autosave.mark_dirty(
                session.clone(),
                EditorRevision::from(revision.value().saturating_add(1)),
                Instant::now(),
            );
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::MarkEditorDirty);
            }
        }
        let presentation = Self::refresh_shared_editor_hosts(&state.editor_bindings, &session);
        if let Some(error) = result
            .err()
            .map(|error| error.to_string())
            .or_else(|| current.err().map(|error| error.to_string()))
            .or_else(|| presentation.err())
            && let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                workspace.assistant_thread_by_id_mut(AssistantDockTab::Check, conversation_id)
            })
        {
            thread.error = Some(if consumed {
                format!("The edit may have been applied; check the document. {error}")
            } else {
                format!("The edit wasn't applied. {error}")
            });
        }
        let _ = window;
        Task::none()
    }

    fn apply_research_edit(
        window: window::Id,
        state: &mut NativeProjectState,
        conversation_id: &str,
        turn_index: usize,
    ) -> Task<Message> {
        use crate::AssistantDockTab;
        let proposal = state.workspace.as_ref().and_then(|workspace| {
            if workspace.assistant_tab() != AssistantDockTab::Research {
                return None;
            }
            let thread = workspace.assistant_thread(AssistantDockTab::Research)?;
            if thread.id != conversation_id || thread.pending.is_some() {
                return None;
            }
            let turn = thread.turns.get(turn_index)?;
            if turn.mode != AssistantDockTab::Research {
                return None;
            }
            let target = turn.result.edit_proposal_target.clone()?;
            let call = turn
                .result
                .response
                .tool_calls
                .iter()
                .find(|call| call.name == "edit_research_document")?;
            let replacement = call.arguments.get("replacement")?.as_str()?.to_owned();
            Some((target, replacement))
        });
        let Some((target, replacement)) = proposal else {
            return Task::none();
        };
        let validated = (|| -> Result<_, String> {
            let workspace = state
                .workspace
                .as_ref()
                .ok_or("The project is unavailable.")?;
            if state.project_mutations.blocks_close() {
                return Err(
                    "Wait for the current project change to finish before applying this edit."
                        .into(),
                );
            }
            let node = workspace
                .node_for_document(&stable_id_string(target.document.as_bytes()))
                .ok_or("The Research document is no longer available.")?;
            let research_root = stable_id_string(
                parchmint_domain::ProjectSection::Research
                    .root_id()
                    .as_bytes(),
            );
            if workspace.explorer().section_id(&node) != Some(research_root.as_str()) {
                return Err("This edit can only change a document still in Research.".into());
            }
            parchmint_assistant_core::edit_proposal::validate_replacement(
                &replacement,
                &target.original,
            )
            .map_err(|_| "The proposed replacement is invalid.")?;
            let binding = state
                .editor_bindings
                .get(&EditorPane::Primary)
                .ok_or("Open the target passage before applying this edit.")?;
            let session = binding.session();
            if state.mounted_documents.get(&EditorPane::Primary) != Some(&target.document)
                || !mount_matches_active_document(
                    workspace
                        .editor()
                        .pane(EditorPane::Primary)
                        .active_document(),
                    target.document,
                )
            {
                return Err(
                    "Open the Research document using Open document before applying this edit."
                        .into(),
                );
            }
            let adapter = state
                .project
                .editor_adapter()
                .cloned()
                .ok_or("The editor is unavailable.")?;
            let revision = adapter
                .revision(session.clone())
                .map_err(|error| error.to_string())?;
            if revision.value() != target.revision {
                return Err("The document changed. Request a new Research edit.".into());
            }
            let projection =
                iced::futures::executor::block_on(adapter.project(session.clone(), revision))
                    .map_err(|_| "Could not verify the current passage.")?;
            let mut block_start = 0_u64;
            let mut unformatted_paragraph = false;
            for block in projection.semantic().blocks() {
                let block_end = block_start.saturating_add(block.scalar_len() as u64);
                if target.start >= block_start && target.end <= block_end {
                    unformatted_paragraph = block.kind()
                        == parchmint_editor_api::SemanticBlockKind::Paragraph
                        && block.marks().is_empty();
                    break;
                }
                block_start = block_end.saturating_add(1);
            }
            if !unformatted_paragraph {
                return Err("The passage formatting changed. Request a new Research edit.".into());
            }
            validate_research_edit_snapshot(
                &target,
                &replacement,
                workspace.explorer().section_id(&node) == Some(research_root.as_str()),
                revision.value(),
                &projection.semantic().plain_text(),
            )?;
            Ok((adapter, session, binding.view(), revision))
        })();
        let (adapter, session, view, revision) = match validated {
            Ok(values) => values,
            Err(error) => {
                if let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                    workspace
                        .assistant_thread_by_id_mut(AssistantDockTab::Research, conversation_id)
                }) {
                    thread.error = Some(error);
                }
                return Task::none();
            }
        };
        let result = adapter.execute(
            session.clone(),
            EditorCommandOrigin::new(view),
            AdapterEditorCommand::new(
                revision,
                EditorCommandKind::ReplaceRangeWithSemanticText {
                    range: EditorSelection::new(target.start.into(), target.end.into()),
                    text: replacement,
                    marks: Vec::new(),
                },
            ),
        );
        let current = adapter.revision(session.clone());
        // Retain the preview only when the adapter confirms execution failed
        // without advancing the document. An ambiguous operation is never replayed.
        let consumed =
            result.is_ok() || current.as_ref().ok().is_none_or(|after| *after > revision);
        if consumed
            && let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                workspace.assistant_thread_by_id_mut(AssistantDockTab::Research, conversation_id)
            })
            && let Some(turn) = thread.turns.get_mut(turn_index)
        {
            turn.result.edit_proposal_target = None;
        }
        if let Ok(after) = current.as_ref()
            && *after > revision
        {
            state
                .autosave
                .mark_dirty(session.clone(), *after, Instant::now());
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::MarkEditorDirty);
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::SetDocumentRevision {
                        document_id: stable_id_string(target.document.as_bytes()),
                        revision: after.value(),
                    });
            }
            state
                .pending_spellchecks
                .insert(view, Instant::now() + Duration::from_millis(400));
        } else if current.is_err() {
            state.autosave.mark_dirty(
                session.clone(),
                EditorRevision::from(revision.value().saturating_add(1)),
                Instant::now(),
            );
            if let Some(workspace) = state.workspace.as_mut() {
                workspace.update(ProjectMessage::MarkEditorDirty);
            }
        }
        let presentation = Self::refresh_shared_editor_hosts(&state.editor_bindings, &session);
        if let Some(error) = result
            .err()
            .map(|error| error.to_string())
            .or_else(|| current.err().map(|error| error.to_string()))
            .or_else(|| presentation.err())
            && let Some(thread) = state.workspace.as_mut().and_then(|workspace| {
                workspace.assistant_thread_by_id_mut(AssistantDockTab::Research, conversation_id)
            })
        {
            thread.error = Some(if consumed {
                format!("The edit may have been applied; check the document. {error}")
            } else {
                format!("The edit wasn't applied. {error}")
            });
        }
        let _ = window;
        Task::none()
    }

    fn assistant_edit_proposal_task(
        window: window::Id,
        state: &mut NativeProjectState,
        conversation_id: &str,
        turn: usize,
        finding: usize,
        evidence: usize,
    ) -> Task<Message> {
        use parchmint_assistant_api::AssistantMode;
        let Some(workspace) = state.workspace.as_ref() else {
            return Task::none();
        };
        let Some(mut origin) =
            workspace.check_edit_origin(conversation_id, turn, finding, evidence)
        else {
            return Task::none();
        };
        let Some(thread) = workspace.assistant_thread(crate::AssistantDockTab::Check) else {
            return Task::none();
        };
        if thread.pending.is_some() || thread.edit_proposal.is_some() {
            return Task::none();
        }
        let context = thread.turns[turn].result.context.clone();
        let parse = |id: &str| stable_id_bytes(id).map(parchmint_domain::NodeId::from_bytes);
        let (Ok(target), Ok(scope), Ok(excluded)) = (
            parse(&origin.scope.target),
            origin
                .scope
                .evidence_scope
                .as_deref()
                .map(parse)
                .transpose(),
            origin
                .scope
                .excluded
                .iter()
                .map(|id| parse(id))
                .collect::<Result<Vec<_>, _>>(),
        ) else {
            return Task::none();
        };
        let Some(ports) = state.project.ports().cloned() else {
            return Task::none();
        };
        let adapter = state.project.editor_adapter().cloned();
        let Some(binding) = state.editor_bindings.get(&EditorPane::Primary) else {
            return Task::none();
        };
        let Some(document) = state.mounted_documents.get(&EditorPane::Primary) else {
            return Task::none();
        };
        let source = &origin.finding_snapshot.evidence[evidence];
        if stable_id_string(document.as_bytes()) != source.document_id
            || adapter
                .as_ref()
                .and_then(|adapter| adapter.revision(binding.session()).ok())
                .is_none_or(|revision| revision.value() != source.document_revision)
        {
            return Task::none();
        }
        origin.session = Some(binding.session());
        let plans = if let Some(adapter) = adapter.as_ref() {
            match Self::project_state_sessions(state)
                .and_then(|sessions| editor_projection_plans(adapter, sessions, &BTreeMap::new()))
            {
                Ok(plans) => plans,
                Err(_) => {
                    state
                        .workspace
                        .as_mut()
                        .unwrap()
                        .assistant_thread_mut(crate::AssistantDockTab::Check)
                        .error = Some("Could not capture the current editor state.".into());
                    return Task::none();
                }
            }
        } else {
            Vec::new()
        };
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_thread_mut(crate::AssistantDockTab::Check);
        thread.next_request = thread.next_request.saturating_add(1);
        let request_id = thread.next_request;
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Check,
            id: request_id,
            prompt: "Propose edit".into(),
            cancelled: cancelled.clone(),
            note_origin: None,
            edit_origin: Some(origin.clone()),
        });
        thread.error = None;
        let request = parchmint_ui_api::AssistantWorkflowRequest {
            mode: AssistantMode::Ask,
            prompt: "Propose edit".into(),
            target: Some(target),
            context_scope: scope,
            selected_text: None,
            selection_is_exclusive: false,
            pinned_context: Vec::new(),
            excluded_context: excluded,
            history: Vec::new(),
            include_notes: false,
            explicit_notes: None,
            create_note: false,
            live_documents: Vec::new(),
            edit_proposal: Some(parchmint_ui_api::AssistantEditProposalRequest {
                finding: origin.finding_snapshot,
                scope: origin.scope,
                context,
                evidence_index: evidence,
            }),
        };
        let capability = state.project.window;
        let session = state.project.session;
        let conversation_id = conversation_id.to_owned();
        Task::perform(
            async move {
                let (sender, receiver) = iced::futures::channel::oneshot::channel();
                worker_pool::submit_assistant(move || {
                    let result = (|| {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                            return Err("Request stopped.".to_owned());
                        }
                        let mut request = request;
                        if let Some(adapter) = adapter {
                            for plan in plans {
                                request.live_documents.push(
                                    iced::futures::executor::block_on(
                                        adapter.project(plan.session, plan.revision),
                                    )
                                    .map_err(|_| {
                                        "Could not capture the current editor state.".to_owned()
                                    })?,
                                );
                            }
                        }
                        let access = ports
                            .access()
                            .map_err(|_| "The project was closed.".to_owned())?;
                        let result = access
                            .assistant(|assistant| {
                                assistant
                                    .ok_or_else(|| {
                                        "The assistant is unavailable for this project.".to_owned()
                                    })?
                                    .run(request, &cancelled)
                                    .map_err(|error| error.to_string())
                            })
                            .map_err(|_| "The project was closed.".to_owned())??;
                        if !ports.is_current() {
                            return Err("The project was closed.".to_owned());
                        }
                        Ok(result)
                    })();
                    let _ = sender.send(result);
                })?;
                receiver
                    .await
                    .map_err(|_| "The assistant worker stopped.".to_owned())?
            },
            move |result| Message::AssistantFinished {
                window,
                capability,
                session,
                tab: crate::AssistantDockTab::Check,
                conversation_id,
                request_id,
                result,
            },
        )
    }

    fn focus_assistant_input(
        state: &mut NativeProjectState,
        target: iced::widget::Id,
    ) -> Task<Message> {
        // An overlay can consume the click before the mounted editor sees it.
        // Iced field focus alone does not blur that separate editor session.
        state.shell.focus(crate::FocusTarget::Inspector);
        for binding in state.editor_bindings.values() {
            let _ = binding.host().blur();
        }
        iced::widget::operation::focus(target)
    }

    fn capture_assistant_selection(
        state: &NativeProjectState,
        pane: EditorPane,
    ) -> Option<crate::project_workspace::AssistantSelectionAttachment> {
        let workspace = state.workspace.as_ref()?;
        let binding = state.editor_bindings.get(&pane)?;
        let document = *state.mounted_documents.get(&pane)?;
        if !mount_matches_active_document(workspace.editor().pane(pane).active_document(), document)
        {
            return None;
        }
        let adapter = state.project.editor_adapter()?;
        let selection = adapter
            .selection_clipboard(binding.session(), binding.view())
            .ok()??;
        let range = adapter.selection(binding.session(), binding.view()).ok()?;
        let text = selection.plain_text();
        if range.is_collapsed()
            || selection.selection() != range
            || text.trim().is_empty()
            || text.len() > parchmint_ui_api::MAX_ASSISTANT_SELECTION_BYTES
        {
            return None;
        }
        Some(crate::project_workspace::AssistantSelectionAttachment {
            selected: parchmint_ui_api::AssistantSelectedText {
                document,
                revision: selection.revision(),
                text: text.to_owned(),
            },
            session: binding.session(),
            range,
        })
    }

    fn assistant_request_task(window: window::Id, state: &mut NativeProjectState) -> Task<Message> {
        use parchmint_assistant_api::AssistantMode;
        let Some(workspace) = state.workspace.as_ref() else {
            return Task::none();
        };
        let tab = workspace.assistant_tab();
        let mode = match tab {
            crate::AssistantDockTab::Ask => AssistantMode::Ask,
            crate::AssistantDockTab::Check => AssistantMode::Check,
            crate::AssistantDockTab::Research => AssistantMode::Research,
            crate::AssistantDockTab::Notes => return Task::none(),
        };
        if workspace.assistant_settings().plan_requests_blocked {
            state
                .workspace
                .as_mut()
                .unwrap()
                .assistant_thread_mut(tab)
                .error = Some("ChatGPT requests are paused. Reconnect in Settings.".into());
            return Task::none();
        }
        let Some(thread) = workspace.assistant_thread(tab) else {
            return Task::none();
        };
        if thread.pending.is_some()
            || (thread.draft.trim().is_empty() && mode != AssistantMode::Check)
        {
            return Task::none();
        }
        let selection_only = mode != AssistantMode::Research && thread.selection_only;
        // Notes accompany retrieved documents automatically in both modes.
        let explicit_notes = None;
        let prompt = if thread.draft.trim().is_empty() {
            crate::project_workspace::DEFAULT_CHECK_PROMPT.to_owned()
        } else {
            thread.draft.trim().to_owned()
        };
        let history = thread
            .turns
            .iter()
            .map(|turn| parchmint_ui_api::AssistantHistoryTurn {
                question: turn.question.clone(),
                answer: assistant_history_answer(&turn.result),
                provider_binding: turn.result.provider_binding.clone(),
                notes_derived: turn.result.notes_derived,
                context_document_ids: turn.result.history_document_ids.clone(),
                captured_context: turn.result.context.clone(),
            })
            .collect();
        let target_id = if mode == AssistantMode::Research {
            None
        } else if mode == AssistantMode::Check {
            workspace.inspector_node_id().map(str::to_owned)
        } else {
            workspace
                .editor()
                .pane(EditorPane::Primary)
                .active_document()
                .and_then(|document| workspace.node_for_document(document))
        };
        let target = target_id
            .as_deref()
            .and_then(|id| stable_id_bytes(id).ok())
            .map(parchmint_domain::NodeId::from_bytes);
        let parse_context = |nodes: &std::collections::BTreeSet<String>| {
            nodes
                .iter()
                .map(|id| stable_id_bytes(id).map(parchmint_domain::NodeId::from_bytes))
                .collect::<Result<Vec<_>, _>>()
        };
        let (pinned_context, excluded_context, context_scope) = {
            match (
                parse_context(&thread.pinned_context),
                parse_context(&thread.excluded_context),
                thread
                    .context_scope
                    .as_deref()
                    .map(stable_id_bytes)
                    .transpose(),
            ) {
                (Ok(pinned), Ok(excluded), Ok(scope)) => (
                    pinned,
                    excluded,
                    scope.map(parchmint_domain::NodeId::from_bytes),
                ),
                _ => {
                    state.workspace.as_mut().unwrap().assistant_thread_mut(tab).error =
                    Some("A saved context item is invalid. Remove it from Project context before trying again.".into());
                    return Task::none();
                }
            }
        };
        if mode == AssistantMode::Check && target.is_none() {
            state
                .workspace
                .as_mut()
                .unwrap()
                .assistant_thread_mut(tab)
                .error = Some("Select a document or group to check.".into());
            return Task::none();
        }
        let Some(ports) = state.project.ports().cloned() else {
            state
                .workspace
                .as_mut()
                .unwrap()
                .assistant_thread_mut(tab)
                .error = Some("The assistant is unavailable for this project.".into());
            return Task::none();
        };
        let adapter = state.project.editor_adapter().cloned();
        let mut selection_attachment_refresh = None;
        let selection_capture = if selection_only {
            let captured = (|| {
                let binding = state.editor_bindings.get(&EditorPane::Primary)?;
                let document = *state.mounted_documents.get(&EditorPane::Primary)?;
                if !mount_matches_active_document(
                    workspace
                        .editor()
                        .pane(EditorPane::Primary)
                        .active_document(),
                    document,
                ) {
                    return None;
                }
                let adapter = adapter.as_ref()?;
                let session = binding.session();
                let range = adapter.selection(session.clone(), binding.view()).ok()?;
                if range.is_collapsed()
                    || range.end().value().saturating_sub(range.start().value())
                        > parchmint_ui_api::MAX_ASSISTANT_SELECTION_BYTES as u64
                {
                    return None;
                }
                let selection = adapter
                    .selection_clipboard(session.clone(), binding.view())
                    .ok()??;
                if selection.selection() != range {
                    return None;
                }
                let text = selection.plain_text();
                if text.trim().is_empty()
                    || text.len() > parchmint_ui_api::MAX_ASSISTANT_SELECTION_BYTES
                {
                    return None;
                }
                Some((
                    parchmint_ui_api::AssistantSelectedText {
                        document,
                        revision: selection.revision(),
                        text: text.to_owned(),
                    },
                    session,
                ))
            })();
            if captured.is_none() {
                state
                    .workspace
                    .as_mut()
                    .unwrap()
                    .assistant_thread_mut(tab)
                    .error =
                    Some(parchmint_assistant_api::AssistantError::SelectionUnavailable.to_string());
                return Task::none();
            }
            captured
        } else if let Some(attachment) = thread.selection_attachment.clone() {
            let selected = &attachment.selected;
            let session = state
                .mounted_documents
                .iter()
                .find(|(_, document)| **document == selected.document)
                .and_then(|(pane, _)| {
                    state
                        .editor_bindings
                        .get(pane)
                        .map(|binding| binding.session())
                })
                .or_else(|| {
                    state
                        .retained_editor_sessions
                        .get(&selected.document)
                        .cloned()
                });
            let validated = session
                .filter(|session| session == &attachment.session)
                .and_then(|session| {
                    adapter
                        .as_ref()?
                        .validate_text_attachment(
                            session,
                            selected.revision,
                            attachment.range,
                            &selected.text,
                        )
                        .ok()
                });
            let Some((revision, range)) = validated else {
                state.workspace.as_mut().unwrap().assistant_thread_mut(tab).error = Some("The attached passage changed or its position can no longer be verified. Reattach the passage.".into());
                return Task::none();
            };
            selection_attachment_refresh = Some((revision, range));
            let mut selected = attachment.selected;
            selected.revision = revision;
            Some((selected, attachment.session))
        } else {
            None
        };
        // Ask never captures an origin for a project mutation.
        let note_origin = None;
        let plans = if let Some(adapter) = adapter.as_ref() {
            match Self::project_state_sessions(state)
                .and_then(|sessions| editor_projection_plans(adapter, sessions, &BTreeMap::new()))
            {
                Ok(plans) => plans,
                Err(_) => {
                    state
                        .workspace
                        .as_mut()
                        .unwrap()
                        .assistant_thread_mut(tab)
                        .error = Some("Could not capture the current editor state.".into());
                    return Task::none();
                }
            }
        } else {
            Vec::new()
        };
        if let Some((selected, session)) = &selection_capture
            && !plans
                .iter()
                .any(|plan| &plan.session == session && plan.revision == selected.revision)
        {
            state
                .workspace
                .as_mut()
                .unwrap()
                .assistant_thread_mut(tab)
                .error = Some(
                "The attached passage changed while it was being captured. Please try again."
                    .into(),
            );
            return Task::none();
        }
        let workspace = state.workspace.as_mut().unwrap();
        if let Some((revision, range)) = selection_attachment_refresh
            && let Some(attachment) = workspace
                .assistant_thread_mut(tab)
                .selection_attachment
                .as_mut()
        {
            attachment.selected.revision = revision;
            attachment.range = range;
        }
        let conversation_id = workspace.assistant_thread_mut(tab).id.clone();
        let context_title = target_id
            .as_deref()
            .and_then(|id| workspace.explorer().title(id))
            .map(str::to_owned);
        workspace.update_assistant_auto_title(
            &conversation_id,
            &prompt,
            "",
            context_title.as_deref(),
        );
        let thread = workspace.assistant_thread_mut(tab);
        let conversation_id = thread.id.clone();
        thread.next_request = thread.next_request.saturating_add(1);
        let request_id = thread.next_request;
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Every request gets its own mailbox, so a late cancelled worker
        // cannot write into a later request or a different conversation.
        let progress = Arc::new(std::sync::Mutex::new(String::new()));
        thread.progress = progress.clone();
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: tab,
            id: request_id,
            prompt: prompt.clone(),
            cancelled: cancelled.clone(),
            note_origin,
            edit_origin: None,
        });
        thread.record_prompt(&prompt);
        thread.clear_draft();
        thread.error = None;
        state
            .workspace
            .as_mut()
            .unwrap()
            .mark_assistant_history_touched();
        if let Err(error) = Self::queue_assistant_conversation(state) {
            let workspace = state.workspace.as_mut().unwrap();
            let thread = workspace.assistant_thread_mut(tab);
            thread.pending = None;
            thread.draft.clone_from(&prompt);
            thread.draft_editor = iced::widget::text_editor::Content::with_text(&prompt);
            workspace.set_assistant_history_error(Some(error));
            return Task::none();
        }
        state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_thread_mut(tab)
            .explicit_notes = None;
        state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_thread_mut(tab)
            .follow_latest();
        let capability = state.project.window;
        let session = state.project.session;
        let request = parchmint_ui_api::AssistantWorkflowRequest {
            mode,
            prompt,
            target,
            context_scope,
            selected_text: selection_capture.map(|(selection, _)| selection),
            selection_is_exclusive: selection_only,
            pinned_context,
            excluded_context,
            history,
            include_notes: false,
            explicit_notes,
            create_note: false,
            live_documents: Vec::new(),
            edit_proposal: None,
        };
        Task::perform(
            async move {
                let (sender, receiver) = iced::futures::channel::oneshot::channel();
                worker_pool::submit_assistant(move || {
                    let result = (|| {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                            return Err("Request stopped.".to_owned());
                        }
                        let mut request = request;
                        if let Some(adapter) = adapter {
                            for plan in plans {
                                request.live_documents.push(
                                    iced::futures::executor::block_on(
                                        adapter.project(plan.session, plan.revision),
                                    )
                                    .map_err(|_| {
                                        "Could not capture the current editor state.".to_owned()
                                    })?,
                                );
                            }
                        }
                        let access = ports
                            .access()
                            .map_err(|_| "The project was closed.".to_owned())?;
                        let result = access
                            .assistant(|assistant| {
                                assistant
                                    .ok_or_else(|| {
                                        "The assistant is unavailable for this project.".to_owned()
                                    })?
                                    .run_with_progress(request, &cancelled, &mut |delta| {
                                        const MAX_PREVIEW_BYTES: usize = 64 * 1024;
                                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                            return;
                                        }
                                        if let Ok(mut preview) = progress.lock() {
                                            let available =
                                                MAX_PREVIEW_BYTES.saturating_sub(preview.len());
                                            let mut end = available.min(delta.len());
                                            while !delta.is_char_boundary(end) {
                                                end -= 1;
                                            }
                                            preview.push_str(&delta[..end]);
                                        }
                                    })
                                    .map_err(|error| error.to_string())
                            })
                            .map_err(|_| "The project was closed.".to_owned())??;
                        if !ports.is_current() {
                            return Err("The project was closed.".to_owned());
                        }
                        Ok(result)
                    })();
                    let _ = sender.send(result);
                })?;
                receiver
                    .await
                    .map_err(|_| "The assistant worker stopped.".to_owned())?
            },
            move |result| Message::AssistantFinished {
                window,
                capability,
                session,
                tab,
                conversation_id,
                request_id,
                result,
            },
        )
    }

    async fn run_native_blocking_operation<T, F>(
        operation_name: &'static str,
        operation: F,
    ) -> NativeTaskResult<T>
    where
        T: Send + 'static,
        F: FnOnce() -> NativeTaskResult<T> + Send + 'static,
    {
        let (sender, receiver) = iced::futures::channel::oneshot::channel();
        Self::launch_worker(operation_name, operation, move |result| {
            sender.send(result).is_ok()
        })
        .map_err(|error| NativeTaskOutcome::failed(operation_name, "worker-launch", error))?;
        receiver.await.map_err(|_| {
            NativeTaskOutcome::failed(
                operation_name,
                "worker-communication",
                format!("{operation_name} worker stopped without a result"),
            )
        })?
    }

    fn export_task(
        window: window::Id,
        ticket: ProjectTaskTicket,
        ports: ProjectUiPorts,
        selection: parchmint_platform_api::UntrustedPathSelection,
        options: ExportRunOptions,
    ) -> Task<Message> {
        let stream = iced::stream::channel(16, async move |mut output| {
            let (worker_sender, mut worker_events) = futures_mpsc::unbounded();
            let progress: Arc<dyn ExportProgressSink> = Arc::new(NativeExportProgressSink {
                sender: worker_sender.clone(),
            });
            let operation = match ports
                .access()
                .map_err(|_| NativeTaskOutcome::StaleSession)
                .and_then(|access| {
                    access
                        .export_target(|export| export.begin_export(progress))
                        .map_err(|_| NativeTaskOutcome::StaleSession)?
                        .map_err(|error| {
                            NativeTaskOutcome::failed("begin export", "adapter", error.to_string())
                        })
                }) {
                Ok(operation) => operation,
                Err(error) => {
                    let _ = output
                        .send(Message::ExportFinished {
                            window,
                            ticket,
                            operation: None,
                            result: Err(error),
                        })
                        .await;
                    return;
                }
            };
            if output
                .send(Message::ExportOperationStarted {
                    window,
                    ticket: ticket.clone(),
                    operation,
                })
                .await
                .is_err()
            {
                return;
            }

            let worker_ports = ports.clone();
            let terminal_sender = worker_sender.clone();
            let spawn = Self::launch_worker(
                "export project",
                move || {
                    worker_ports
                        .access()
                        .map_err(|_| NativeTaskOutcome::StaleSession)
                        .and_then(|access| {
                            access
                                .export_target(|export| {
                                    export.export_to_path(operation, selection, options)
                                })
                                .map_err(|_| NativeTaskOutcome::StaleSession)?
                                .map_err(|error| {
                                    NativeTaskOutcome::failed(
                                        "export project",
                                        "adapter",
                                        error.to_string(),
                                    )
                                })
                        })
                },
                move |result| {
                    terminal_sender
                        .unbounded_send(ExportWorkerEvent::Finished(result))
                        .is_ok()
                },
            );
            if let Err(error) = spawn {
                let _ = worker_sender.unbounded_send(ExportWorkerEvent::Finished(Err(
                    NativeTaskOutcome::failed("export project", "worker-launch", error),
                )));
            }
            drop(worker_sender);

            while let Some(event) = worker_events.next().await {
                let terminal = matches!(event, ExportWorkerEvent::Finished(_));
                let message = match event {
                    ExportWorkerEvent::Progress(progress) => Message::ExportProgressed {
                        window,
                        ticket: ticket.clone(),
                        operation,
                        progress,
                    },
                    ExportWorkerEvent::Finished(result) => Message::ExportFinished {
                        window,
                        ticket: ticket.clone(),
                        operation: Some(operation),
                        result,
                    },
                };
                if output.send(message).await.is_err() || terminal {
                    break;
                }
            }
        });
        Task::run(stream, |message| message)
    }

    async fn run_search(start: SearchStart) -> NativeTaskResult<Vec<SearchBatchResult>> {
        let (sender, receiver) = iced::futures::channel::oneshot::channel();
        Self::launch_worker(
            "run global search",
            move || {
                start
                    .job
                    .run()
                    .and_then(|_| start.batches.into_iter().collect())
                    .map_err(|error| {
                        NativeTaskOutcome::from_service_error("run global search", error)
                    })
            },
            move |result| sender.send(result).is_ok(),
        )
        .map_err(|error| NativeTaskOutcome::failed("run global search", "worker-launch", error))?;
        receiver.await.map_err(|_| {
            NativeTaskOutcome::failed(
                "run global search",
                "worker-communication",
                "search worker stopped without a result",
            )
        })?
    }

    fn start_global_search(
        window: window::Id,
        workspace: &mut ProjectWorkspace,
        feeds: Option<&AsyncServiceFeeds>,
        request: SearchRequest,
    ) -> Task<Message> {
        let ticket = workspace.begin_task(ProjectTask::GlobalSearch {
            generation: request.generation,
        });
        let Some(feeds) = feeds else {
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::Failed(
                    "Project search is unavailable for this session.".into(),
                ),
            ));
            return Task::none();
        };
        let start = feeds.search().start(request);
        Task::perform(Self::run_search(start), move |result| {
            Message::SearchFinished {
                window,
                ticket,
                result,
            }
        })
    }

    fn fail_pending_global_search(
        workspace: &mut ProjectWorkspace,
        pending_search: &mut Option<SearchRequest>,
        reason: String,
    ) {
        let Some(request) = pending_search.take() else {
            return;
        };
        let ticket = workspace.begin_task(ProjectTask::GlobalSearch {
            generation: request.generation,
        });
        workspace.accept_completion(ProjectTaskCompletion::for_ticket(
            ticket,
            ProjectTaskPayload::Failed(reason),
        ));
    }

    fn fail_pending_export(
        workspace: &mut ProjectWorkspace,
        pending_export: &mut Option<PendingExport>,
        reason: String,
    ) {
        let Some(export) = pending_export.take() else {
            return;
        };
        workspace.accept_completion(ProjectTaskCompletion::for_ticket(
            export.ticket,
            ProjectTaskPayload::Failed(reason),
        ));
    }

    fn autosave_tick(&mut self, now: Instant) -> Task<Message> {
        let mut tasks = Vec::new();
        for (window, native) in &mut self.windows {
            let NativeWindow::Project(state) = native else {
                continue;
            };
            expire_workspace_notifications(&mut state.notifications, now);
            if state.assistant_history_debounce.due(now)
                && let Err(error) = Self::queue_assistant_conversation(state)
                && let Some(workspace) = state.workspace.as_mut()
            {
                workspace.set_assistant_history_error(Some(error));
            }
            let due_spellchecks = state
                .pending_spellchecks
                .iter()
                .filter_map(|(view, due)| (*due <= now).then_some(*view))
                .collect::<Vec<_>>();
            for view in due_spellchecks {
                state.pending_spellchecks.remove(&view);
                if let Ok(task) = Self::spellcheck_task(*window, state, view) {
                    tasks.push(task);
                }
            }
            let due_inspector_commits = state.deferred_inspector_commits.take_due(now);
            if !due_inspector_commits.is_empty() {
                for effect in due_inspector_commits {
                    Self::enqueue_deferred_inspector_commit(state, effect);
                }
                tasks.push(Self::launch_next_persistent_mutation(*window, state));
            }
            if state.autosave.should_save(now)
                && !state.project_mutations.blocks_close()
                && !state.opaque_mutations.blocks_close()
            {
                if state.workspace.is_none() {
                    continue;
                }
                let Some(ports) = state.project.ports().cloned() else {
                    continue;
                };
                let Some(adapter) = state.project.editor_adapter().cloned() else {
                    continue;
                };
                let plans = match Self::projection_plans(state) {
                    Ok(plans) => plans,
                    Err(error) => {
                        self.status = Some(DesktopStatus::Error(error));
                        continue;
                    }
                };
                let through_revision = state
                    .workspace
                    .as_ref()
                    .expect("workspace presence was checked above")
                    .project_revision();
                let ticket = AutosaveTicket {
                    dirty_sessions: state.autosave.dirty_sessions.clone(),
                };
                state.autosave.save_in_flight = true;
                state
                    .workspace
                    .as_mut()
                    .expect("workspace presence was checked above")
                    .update(ProjectMessage::StartSave(through_revision));
                let window = *window;
                tasks.push(Self::autosave_task(
                    window,
                    ports,
                    adapter,
                    plans,
                    ticket,
                    ProjectSaveKind::Autosave,
                ));
                continue;
            }
            if !state.autosave.should_capture_recovery(now)
                || state.project_mutations.blocks_close()
                || state.opaque_mutations.blocks_close()
            {
                continue;
            }
            let Some(ports) = state.project.ports().cloned() else {
                continue;
            };
            let Some(adapter) = state.project.editor_adapter().cloned() else {
                continue;
            };
            let plans = match Self::projection_plans(state) {
                Ok(plans) => plans,
                Err(error) => {
                    self.status = Some(DesktopStatus::Error(error));
                    continue;
                }
            };
            if plans.is_empty() {
                continue;
            }
            state.autosave.recovery_projection_in_flight = true;
            state.autosave.last_recovery_projection = Some(now);
            tasks.push(Self::recovery_projection_task(
                *window, ports, adapter, plans,
            ));
        }
        Task::batch(tasks)
    }

    fn start_projection_save(
        &mut self,
        window: window::Id,
        kind: ProjectSaveKind,
    ) -> Task<Message> {
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            return Task::none();
        };
        if state.autosave.save_in_flight
            || state.autosave.recovery_projection_in_flight
            || state.project_mutations.blocks_close()
            || state.opaque_mutations.blocks_close()
        {
            if kind == ProjectSaveKind::Explicit {
                state.autosave.explicit_save_waiting = true;
            }
            return Task::none();
        }
        let Some(ports) = state.project.ports().cloned() else {
            self.status = Some(DesktopStatus::Error(
                "This project session has no persistence port.".into(),
            ));
            return Task::none();
        };
        let Some(adapter) = state.project.editor_adapter().cloned() else {
            self.status = Some(DesktopStatus::Error(
                "project editor adapter is unavailable".into(),
            ));
            return Task::none();
        };
        let plans = match Self::projection_plans(state) {
            Ok(plans) => plans,
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                return Task::none();
            }
        };
        if !state.autosave.requires_projection_save(!plans.is_empty()) {
            state.autosave.explicit_save_waiting = false;
            return Task::none();
        }
        let ticket = AutosaveTicket {
            dirty_sessions: state.autosave.dirty_sessions.clone(),
        };
        state.autosave.save_in_flight = true;
        state.autosave.explicit_save_waiting = false;
        let through_revision = state
            .workspace
            .as_ref()
            .map_or(0, |workspace| workspace.project_revision());
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.update(ProjectMessage::StartSave(through_revision));
        }
        Self::autosave_task(window, ports, adapter, plans, ticket, kind)
    }

    fn open_launcher_window(&mut self) -> Task<Message> {
        let capture_request = self.capture.as_ref().and_then(|capture| {
            matches!(capture.request.target, NativeCaptureTarget::Launcher)
                .then(|| capture.request.clone())
        });
        let (id, task) = window::open(capture_request.as_ref().map_or_else(
            || window_settings((900.0, 620.0), (720, 480)),
            capture_window_settings,
        ));
        self.callbacks.project_window_created(LAUNCHER_CAPABILITY);
        self.windows.insert(id, NativeWindow::Launcher);
        if capture_request.is_some() {
            self.capture
                .as_mut()
                .expect("capture state was checked above")
                .window = Some(id);
        }
        task.map(Message::WindowOpened)
    }

    fn activate_reconciled_project(
        &mut self,
        window: window::Id,
        recovered_document: Option<parchmint_domain::DocumentId>,
    ) -> Task<Message> {
        let Some(NativeWindow::Project(mut state)) = self.windows.remove(&window) else {
            return Task::none();
        };
        if let Some(workspace) = state.workspace.as_ref() {
            workspace.cancel_chatgpt_sign_in();
        }
        let mut sessions = Vec::new();
        for (_, binding) in std::mem::take(&mut state.editor_bindings) {
            let session = binding.session();
            let _ = binding.detach();
            if !sessions.contains(&session) {
                sessions.push(session);
            }
        }
        for session in state.retained_editor_sessions.values() {
            if !sessions.contains(session) {
                sessions.push(session.clone());
            }
        }
        if let Some(adapter) = state.project.editor_adapter() {
            for session in sessions {
                iced::futures::executor::block_on(adapter.close(session));
            }
        }
        state.editor_hosts = EditorHostSlots::default();
        state.mounted_documents.clear();
        state.retained_editor_sessions.clear();
        state.autosave.reset_sessions();
        state.spellcheck_generation.clear();
        state.pending_spellchecks.clear();
        state.spelling_issues.clear();
        state.pending_spelling_menu = None;
        state.spelling_menu = None;
        state.recovery_acceptance = None;

        if let (Some(document), Some(project_ui), Some(workspace)) = (
            recovered_document,
            state.project.project_ui.as_ref(),
            state.workspace.as_mut(),
        ) && project_ui
            .snapshot
            .documents
            .iter()
            .any(|candidate| candidate.document_id == document)
        {
            let title = project_ui
                .snapshot
                .project
                .nodes
                .iter()
                .find_map(|(_, node)| match node.kind {
                    parchmint_domain::NodeKind::Document(candidate) if candidate == document => {
                        Some(node.title.clone())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| "Recovered document".to_owned());
            workspace
                .editor_mut()
                .update(crate::EditorMessage::OpenTab {
                    pane: EditorPane::Primary,
                    tab: crate::TabSpec::new(stable_id_string(document.as_bytes()), title),
                });
        }

        let effects = match Self::restored_workspace_effects(&mut state) {
            Ok(effects) => effects,
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                Vec::new()
            }
        };
        let task = Self::project_effect_tasks(
            window,
            state.effect_executor.clone(),
            effects,
            state.workspace.as_deref(),
        );
        self.windows.insert(window, NativeWindow::Project(state));
        task
    }

    fn open_project_window(&mut self, project: NativeProjectWindow) -> Task<Message> {
        let capture_request = self.capture.as_ref().and_then(|capture| {
            matches!(capture.request.target, NativeCaptureTarget::Project(_))
                .then(|| capture.request.clone())
        });
        let capture_destination =
            capture_request
                .as_ref()
                .and_then(|capture| match capture.target {
                    NativeCaptureTarget::Project(destination) => Some(destination),
                    NativeCaptureTarget::Launcher => None,
                });
        let (id, task) = window::open(capture_destination.map_or_else(
            || window_settings((1280.0, 720.0), ShellLayout::MIN_WINDOW_SIZE),
            |_| capture_window_settings(capture_request.as_ref().expect("capture request exists")),
        ));
        self.project_windows.insert(project.window, id);
        self.callbacks.project_window_created(project.window);
        let workspace_load = project
            .project_ui
            .as_ref()
            .map_or_else(Task::none, |project| {
                Self::workspace_load_task(id, project.ports.clone(), project.snapshot.project.id)
            });
        let mut workspace = project
            .project_ui
            .as_ref()
            .map(|project| Box::new(ProjectWorkspace::from_snapshot(project.snapshot.as_ref())));
        if let Some(workspace) = workspace.as_mut() {
            workspace.begin_session(
                project.session.generation(),
                project
                    .project_ui
                    .as_ref()
                    .map_or(0, |project| project.snapshot.project.revision.value()),
            );
            if let Some(project_ui) = project.project_ui.as_ref() {
                let restored = project_ui
                    .ports
                    .access()
                    .map_err(|error| error.to_string())
                    .and_then(|access| {
                        access
                            .assistant(|assistant| {
                                assistant.map(|service| service.conversation_snapshot())
                            })
                            .map_err(|error| error.to_string())
                    })
                    .and_then(|snapshot| snapshot.transpose());
                match restored {
                    Ok(Some(snapshot)) => {
                        if let Err(error) = workspace.restore_assistant_conversations(snapshot) {
                            workspace.set_assistant_history_error(Some(error));
                        }
                    }
                    Err(error) => workspace.set_assistant_history_error(Some(error)),
                    Ok(None) => {}
                }
            }
        }
        let editor_hosts = EditorHostSlots::default();
        let editor_bindings = BTreeMap::new();
        let mounted_documents = BTreeMap::new();
        let retained_editor_sessions = BTreeMap::new();
        let effect_executor = project.project_ui.as_ref().map(|project| {
            NativeProjectEffectExecutor::new(project.ports.clone(), Arc::clone(&project.snapshot))
        });
        let service_feeds = project
            .project_ui
            .as_ref()
            .map(|project| AsyncServiceFeeds::new(project.ports.clone()));
        let mut shell = Shell::new(project.window);
        if let Some(destination) = capture_destination {
            shell.select_destination(destination);
        }
        self.windows.insert(
            id,
            NativeWindow::Project(Box::new(NativeProjectState {
                project: project.clone(),
                shell,
                workspace,
                editor_hosts,
                editor_bindings,
                mounted_documents,
                retained_editor_sessions,
                assistant_interaction_generation: 0,
                pending_assistant_navigation: None,
                assistant_history_debounce: AssistantHistoryDebounce::default(),
                draft_initialization_succeeded: false,
                draft_initialization_committed: false,
                pending_hierarchy_rename_focus: None,
                focus_titlebar_hidden: false,
                pending_metadata_field_creation_focus: false,
                effect_executor,
                synopsis_commits: SynopsisCommitQueue::default(),
                deferred_inspector_commits: DeferredInspectorCommitQueue::default(),
                notifications: Vec::new(),
                notification_drawer_open: false,
                project_mutations: ProjectMutationState::default(),
                opaque_mutations: OpaqueMutationState::default(),
                service_feeds,
                recovery_acceptance: None,
                active_export: None,
                export_destination: None,
                pending_export: None,
                autosave: AutosaveState::default(),
                pending_global_search: None,
                next_spellcheck_generation: 0,
                spellcheck_generation: BTreeMap::new(),
                pending_spellchecks: BTreeMap::new(),
                spelling_issues: BTreeMap::new(),
                pending_spelling_menu: None,
                spelling_menu: None,
                suppress_next_context_menu_dismissal: false,
                refresh_spellcheck_view: None,
                modifiers: keyboard::Modifiers::default(),
                resizing: None,
                pointer_down: false,
                modal_focus: ModalFocus::Cancel,
            })),
        );
        if capture_destination.is_some() {
            let capture = self
                .capture
                .as_mut()
                .expect("capture state was checked above");
            capture.window = Some(id);
            capture.workspace_loaded = project.project_ui.is_none();
        }
        let recovery_task = match self.windows.get_mut(&id) {
            Some(NativeWindow::Project(state)) => {
                let session = state.project.session;
                match (state.workspace.as_mut(), state.service_feeds.as_ref()) {
                    (Some(workspace), Some(feeds)) => {
                        let ticket = workspace.begin_recovery_reconciliation();
                        let job = feeds.reconcile_recovery();
                        Task::perform(Self::run_service_job(job), move |result| {
                            Message::RecoveryReconciled {
                                window: id,
                                session,
                                ticket,
                                result,
                            }
                        })
                    }
                    (Some(workspace), None) => {
                        let ticket = workspace.begin_recovery_reconciliation();
                        workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                            ticket,
                            ProjectTaskPayload::Failed(
                                "Recovery reconciliation is unavailable for this project session."
                                    .to_owned(),
                            ),
                        ));
                        Task::none()
                    }
                    _ => Task::none(),
                }
            }
            _ => Task::none(),
        };
        Task::batch([
            task.map(Message::WindowOpened),
            workspace_load,
            recovery_task,
        ])
    }

    fn choose_directory(&mut self, create: bool, capability: WindowCapability) -> Task<Message> {
        if self.opening_project {
            return Task::none();
        }
        self.opening_project = true;
        let callbacks = Arc::clone(&self.callbacks);
        Task::perform(
            Self::run_blocking_operation("choose project directory", move || {
                callbacks.choose_project_directory(
                    capability,
                    if create {
                        "Choose New Project Location"
                    } else {
                        "Open ParchMint Project"
                    },
                )
            }),
            move |result| Message::DirectoryChosen { create, result },
        )
    }

    fn finish_directory_choice(
        &mut self,
        create: bool,
        result: Result<Option<PathBuf>, String>,
    ) -> Task<Message> {
        self.opening_project = false;
        match result {
            Ok(Some(directory)) if create => {
                let title = self.launcher.new_project().title();
                let destination = directory.join(suggested_directory_name(title));
                self.launcher
                    .new_project_mut()
                    .set_destination(destination.display().to_string());
                Task::none()
            }
            Ok(Some(project)) => self.route_project_open(project),
            Ok(None) => Task::none(),
            Err(error) => {
                self.status = Some(DesktopStatus::Error(error));
                Task::none()
            }
        }
    }

    fn route_recent_project_open(&mut self, project: PathBuf) -> Task<Message> {
        if !project.exists() {
            self.status = Some(DesktopStatus::Error(format!(
                "The project at {} is no longer available. It may have been moved or deleted.",
                project.display()
            )));
            let callbacks = Arc::clone(&self.callbacks);
            return Task::perform(
                async move { callbacks.recent_projects() },
                Message::RecentProjectsRefreshed,
            );
        }
        self.route_project_open(project)
    }

    fn route_default_workspace(&mut self) -> Task<Message> {
        let project = self
            .callbacks
            .default_workspace()
            .expect("default workspace path");
        let callbacks = Arc::clone(&self.callbacks);
        self.opening_project = true;
        Task::perform(
            Self::run_native_blocking_operation("open workspace", move || {
                callbacks
                    .open_default_workspace()
                    .map_err(|error| NativeTaskOutcome::failed("open workspace", "callback", error))
            }),
            move |result| Message::ProjectOpenFinished {
                project: project.clone(),
                result,
            },
        )
    }

    fn route_project_open(&mut self, project: PathBuf) -> Task<Message> {
        if self.opening_project {
            return Task::none();
        }
        self.opening_project = true;
        let callbacks = Arc::clone(&self.callbacks);
        let worker_project = project.clone();
        Task::perform(
            Self::run_native_blocking_operation("open project", move || {
                callbacks
                    .open_project(worker_project)
                    .map_err(|error| NativeTaskOutcome::failed("open project", "callback", error))
            }),
            move |result| Message::ProjectOpenFinished {
                project: project.clone(),
                result,
            },
        )
    }

    fn route_project_create(&mut self) -> Task<Message> {
        if self.opening_project {
            return Task::none();
        }
        let draft = self.launcher.new_project();
        let request = NativeNewProjectRequest {
            title: draft.title().trim().to_owned(),
            destination: PathBuf::from(draft.destination().trim()),
            author: draft
                .author()
                .map(str::trim)
                .filter(|author| !author.is_empty())
                .map(str::to_owned),
        };
        if request.title.is_empty() || request.destination.as_os_str().is_empty() {
            self.status = Some(DesktopStatus::Error(
                "Enter a project title and choose a destination.".to_owned(),
            ));
            return Task::none();
        }
        let project = request.destination.clone();
        self.opening_project = true;
        let callbacks = Arc::clone(&self.callbacks);
        Task::perform(
            Self::run_native_blocking_operation("create project", move || {
                callbacks
                    .create_project(request)
                    .map_err(|error| NativeTaskOutcome::failed("create project", "callback", error))
            }),
            move |result| Message::ProjectOpenFinished {
                project: project.clone(),
                result,
            },
        )
    }

    fn finish_project_open(
        &mut self,
        project: PathBuf,
        result: NativeTaskResult<NativeProjectOpenResult>,
    ) -> Task<Message> {
        let task = match result {
            Ok(NativeProjectOpenResult::Opened(window)) => {
                self.status = None;
                self.creating_project = false;
                self.project_chooser = None;
                self.launcher.add_recent_project(
                    window
                        .project_ui
                        .as_ref()
                        .map(|project| project.snapshot.project.display_title.as_str())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| {
                            window
                                .project
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("Untitled Project")
                        }),
                    window.project.display().to_string(),
                    "just now",
                );
                // Replace the untouched first-launch workspace when the writer
                // chooses a project, retaining it whenever it contains authored data.
                let blank_workspace = self.callbacks.default_workspace().and_then(|path| {
                    self.windows.iter().find_map(|(id, native)| match native {
                        NativeWindow::Project(state)
                            if state.project.project == path
                                && state.autosave.is_clean()
                                && state.project.project_ui.as_ref().is_some_and(|ui| {
                                    ui.snapshot.project.revision.value() == 0
                                        && ui.snapshot.documents.len() == 1
                                        && ui
                                            .snapshot
                                            .documents
                                            .iter()
                                            .all(|doc| doc.body == "<p></p>")
                                }) =>
                        {
                            Some(*id)
                        }
                        _ => None,
                    })
                });
                let close_blank =
                    blank_workspace.map_or_else(Task::none, |id| self.close_window(id));
                let open_project = self.open_project_window(window);
                let close_launcher = self
                    .windows
                    .iter()
                    .find_map(|(id, window)| {
                        matches!(window, NativeWindow::Launcher).then_some(*id)
                    })
                    .map_or_else(Task::none, |id| self.finish_close(id));
                Task::batch([open_project, close_launcher, close_blank])
            }
            Ok(NativeProjectOpenResult::Focused(capability)) => {
                self.status = None;
                self.project_chooser = None;
                self.project_windows
                    .get(&capability)
                    .copied()
                    .map_or_else(Task::none, window::gain_focus)
            }
            Ok(NativeProjectOpenResult::Locked) => {
                self.status = Some(DesktopStatus::Error(format!(
                    "Project is already open: {}",
                    project.display()
                )));
                Task::none()
            }
            Err(NativeTaskOutcome::StaleSession) => Task::none(),
            Err(NativeTaskOutcome::Unavailable) => {
                self.status = Some(DesktopStatus::Error(
                    "Project opening is currently unavailable.".to_owned(),
                ));
                Task::none()
            }
            Err(NativeTaskOutcome::Failed { message }) => {
                self.status = Some(DesktopStatus::Error(message));
                Task::none()
            }
        };
        if self.windows.is_empty() {
            if self
                .callbacks
                .default_workspace()
                .is_some_and(|path| path != project)
            {
                return Task::batch([task, self.route_default_workspace()]);
            }
            Task::batch([task, self.open_launcher_window()])
        } else {
            task
        }
    }

    fn close_window(&mut self, id: window::Id) -> Task<Message> {
        if self.closing_windows.contains(&id) || self.github_warn_close(id) {
            return Task::none();
        }
        if let Some(NativeWindow::Project(state)) = self.windows.get(&id)
            && let Some(workspace) = state.workspace.as_ref()
        {
            workspace.cancel_chatgpt_sign_in();
        }
        let Some(window) = self.windows.get(&id) else {
            return Task::none();
        };
        let NativeWindow::Project(state) = window else {
            return self.finish_close(id);
        };
        if !self.closing_windows.insert(id) {
            return Task::none();
        }
        let has_deferred_inspector_commits = !state.deferred_inspector_commits.pending.is_empty();
        if has_deferred_inspector_commits {
            let NativeWindow::Project(state) = self
                .windows
                .get_mut(&id)
                .expect("project window remains live while close waits")
            else {
                unreachable!("project window kind was checked above")
            };
            for effect in state.deferred_inspector_commits.take_all() {
                Self::enqueue_deferred_inspector_commit(state, effect);
            }
            state.autosave.close_after_save = true;
            self.status = Some(DesktopStatus::Info(
                "Finishing outline changes before closing…".to_owned(),
            ));
            return Self::launch_next_persistent_mutation(id, state);
        }
        let NativeWindow::Project(state) = self
            .windows
            .get(&id)
            .expect("project window remains live while close waits")
        else {
            unreachable!("project window kind was checked above")
        };
        if state.project_mutations.blocks_close() || state.opaque_mutations.blocks_close() {
            let NativeWindow::Project(state) = self
                .windows
                .get_mut(&id)
                .expect("project window remains live while close waits")
            else {
                unreachable!("project window kind was checked above")
            };
            state.autosave.close_after_save = true;
            let retry = Self::retry_pending_mutations(id, state);
            self.status = Some(DesktopStatus::Info(
                "Finishing project changes before closing…".to_owned(),
            ));
            return retry;
        }
        if state.autosave.save_in_flight || state.autosave.recovery_projection_in_flight {
            let NativeWindow::Project(state) = self
                .windows
                .get_mut(&id)
                .expect("project window remains live while close waits")
            else {
                unreachable!("project window kind was checked above")
            };
            state.autosave.close_after_save = true;
            self.status = Some(DesktopStatus::Info(
                "Finishing the current save before closing…".to_owned(),
            ));
            return Task::none();
        }
        self.continue_close_window(id)
    }

    fn continue_close_window(&mut self, id: window::Id) -> Task<Message> {
        if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id)
            && let Some(index) = state
                .notifications
                .iter()
                .position(|notification| notification.requires_acknowledgement)
        {
            let notice = state.notifications.remove(index);
            state.notifications.push(notice);
            state.notification_drawer_open = true;
            state.autosave.close_after_save = false;
            self.closing_windows.remove(&id);
            return Task::none();
        }
        let Some(NativeWindow::Project(state)) = self.windows.get(&id) else {
            return Task::none();
        };
        if state.project_mutations.blocks_close()
            || state.opaque_mutations.blocks_close()
            || state.autosave.save_in_flight
            || state.autosave.recovery_projection_in_flight
            || state
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.editor().has_pending_scratch())
        {
            let NativeWindow::Project(state) = self
                .windows
                .get_mut(&id)
                .expect("project window remains live while queued close waits")
            else {
                unreachable!("project window kind was checked above")
            };
            state.autosave.close_after_save = true;
            return Task::none();
        }
        let github_recovery = self.github_is_recovering(id);
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&id) else {
            return Task::none();
        };
        if let Some(workspace) = state.workspace.as_mut() {
            workspace.cancel_assistant_requests();
        }
        if let Err(error) = Self::queue_assistant_conversation(state) {
            self.status = None;
            self.closing_windows.remove(&id);
            self.close_failures.insert(state.project.window, error);
            return Task::none();
        }
        let project = state.project.project.clone();
        let is_clean = state.autosave.is_clean();
        let callbacks = Arc::clone(&self.callbacks);
        let persist = Self::workspace_persist_task(id, state);
        let plans = match if github_recovery {
            Ok(Vec::new())
        } else {
            Self::projection_plans(state)
        } {
            Ok(plans) => plans,
            Err(error) => {
                self.status = None;
                self.closing_windows.remove(&id);
                self.close_failures.insert(state.project.window, error);
                return Task::none();
            }
        };
        let ports = state.project.ports().cloned();
        let adapter = state.project.editor_adapter().cloned();
        let has_plans = !plans.is_empty();
        let save_assistant_history = state
            .workspace
            .as_ref()
            .is_some_and(|workspace| workspace.assistant_history_touched());
        self.status = Some(DesktopStatus::Info(if is_clean {
            "Closing project…".to_owned()
        } else {
            "Saving project before closing…".to_owned()
        }));
        let close = Task::perform(
            Self::run_blocking_operation("close project", move || {
                Ok(run_projection_sequence(
                    &plans,
                    |plan| {
                        let ports = ports
                            .as_ref()
                            .ok_or_else(|| "project persistence port is unavailable".to_owned())?;
                        let adapter = adapter
                            .as_ref()
                            .ok_or_else(|| "project editor adapter is unavailable".to_owned())?;
                        Self::persist_projection(ports, adapter.as_ref(), plan)
                    },
                    || {
                        if save_assistant_history && let Some(ports) = ports.as_ref() {
                            let access = ports.access().map_err(|error| error.to_string())?;
                            access
                                .assistant(|assistant| {
                                    assistant.map(|service| service.flush_conversation())
                                })
                                .map_err(|error| error.to_string())?
                                .transpose()?;
                        }
                        let result = if github_recovery || is_clean && !has_plans {
                            callbacks.close_clean_project(project)
                        } else {
                            callbacks.close_project(project)
                        };
                        // Only a window that stays open needs the projected state.
                        // Keep the original close error if refreshing it also fails.
                        let snapshot = if result.is_err() {
                            ports.as_ref().and_then(|ports| {
                                ports
                                    .access()
                                    .ok()?
                                    .snapshot(|query| query.snapshot())
                                    .ok()?
                                    .ok()
                            })
                        } else {
                            None
                        };
                        Ok(CloseCompletion { snapshot, result })
                    },
                ))
            }),
            move |result| Message::ProjectCloseFinished { window: id, result },
        );
        persist.chain(close)
    }

    fn finish_close(&mut self, id: window::Id) -> Task<Message> {
        self.clear_github_window(id);
        self.closing_windows.remove(&id);
        if let Some(NativeWindow::Project(state)) = self.windows.get(&id)
            && let Some(workspace) = state.workspace.as_ref()
        {
            workspace.cancel_chatgpt_sign_in();
        }
        let removed = self.windows.remove(&id);
        match removed {
            Some(NativeWindow::Project(mut state)) => {
                if let Some(workspace) = state.workspace.as_mut() {
                    workspace.cancel_assistant_requests();
                }
                Self::teardown_editor_sessions(&mut state);
                self.project_windows.remove(&state.project.window);
                self.close_failures.remove(&state.project.window);
                self.callbacks
                    .project_window_destroyed(state.project.window);
            }
            Some(NativeWindow::Launcher) => {
                self.callbacks.project_window_destroyed(LAUNCHER_CAPABILITY);
            }
            None => {}
        };
        // Persistence and failure handling are complete. Dismiss the native
        // window before Iced releases its UI cache and graphics surface.
        let close = window::set_mode(id, window::Mode::Hidden).chain(window::close(id));
        if self.windows.is_empty() {
            close.chain(iced::exit())
        } else {
            close
        }
    }

    fn teardown_editor_sessions(state: &mut NativeProjectState) {
        let mut sessions = state
            .retained_editor_sessions
            .values()
            .cloned()
            .collect::<BTreeSet<_>>();
        for (_, binding) in std::mem::take(&mut state.editor_bindings) {
            sessions.insert(binding.session());
            let _ = binding.detach();
        }
        if let Some(adapter) = state.project.editor_adapter() {
            for session in sessions {
                iced::futures::executor::block_on(adapter.close(session));
            }
        }
        state.retained_editor_sessions.clear();
        state.mounted_documents.clear();
        state.autosave.reset_sessions();
    }

    fn prune_durable_unmounted_sessions(state: &mut NativeProjectState) {
        let mounted = state
            .editor_bindings
            .values()
            .map(MountedEditorBinding::session)
            .collect::<BTreeSet<_>>();
        // An unmounted document can still have an open tab in the single
        // editor. Retain its session (and undo history) until that tab closes.
        let open_documents = state
            .workspace
            .as_ref()
            .map_or_else(BTreeSet::new, |workspace| {
                [EditorPane::Primary, EditorPane::Companion]
                    .into_iter()
                    .flat_map(|pane| workspace.editor().pane(pane).tabs().iter())
                    .filter_map(|tab| stable_id_bytes(tab.id()).ok())
                    .map(parchmint_domain::DocumentId::from_bytes)
                    .collect::<BTreeSet<_>>()
            });
        let removable = state
            .retained_editor_sessions
            .iter()
            .filter(|(document, session)| {
                !open_documents.contains(document)
                    && !mounted.contains(*session)
                    && !state.autosave.dirty_sessions.contains_key(*session)
            })
            .map(|(document, session)| (*document, session.clone()))
            .collect::<Vec<_>>();
        for (document, session) in removable {
            state.retained_editor_sessions.remove(&document);
            state.autosave.projected_sessions.remove(&session);
            if let Some(adapter) = state.project.editor_adapter() {
                iced::futures::executor::block_on(adapter.close(session));
            }
        }
    }

    fn prune_deleted_document_sessions(state: &mut NativeProjectState, snapshot: &ProjectSnapshot) {
        let live = snapshot
            .project
            .nodes
            .iter()
            .filter_map(|(_, node)| match node.kind {
                parchmint_domain::NodeKind::Document(document) => Some(document),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let deleted = state
            .retained_editor_sessions
            .keys()
            .chain(state.mounted_documents.values())
            .filter(|document| !live.contains(document))
            .copied()
            .collect::<BTreeSet<_>>();
        for document in deleted {
            let panes = state
                .mounted_documents
                .iter()
                .filter_map(|(pane, mounted)| (*mounted == document).then_some(*pane))
                .collect::<Vec<_>>();
            let mut sessions = BTreeSet::new();
            for pane in panes {
                state.mounted_documents.remove(&pane);
                if let Some(binding) = state.editor_bindings.remove(&pane) {
                    sessions.insert(binding.session());
                    let _ = binding.detach();
                }
                state.editor_hosts.remove(pane);
            }
            if let Some(session) = state.retained_editor_sessions.remove(&document) {
                sessions.insert(session);
            }
            for session in sessions {
                state.autosave.dirty_sessions.remove(&session);
                state.autosave.projected_sessions.remove(&session);
                if let Some(adapter) = state.project.editor_adapter() {
                    iced::futures::executor::block_on(adapter.close(session));
                }
            }
        }
    }
}

fn restored_document_effect(pane: EditorPane, document: String) -> ProjectEffect {
    match pane {
        EditorPane::Primary => ProjectEffect::OpenDocumentInPrimary(document),
        EditorPane::Companion => ProjectEffect::OpenDocumentInCompanion(document),
    }
}

struct ClipboardMutation {
    editor_session: SharedEditorSession,
    revision: EditorRevision,
    active_style: parchmint_domain::StyleId,
    presentation_error: Option<String>,
    feedback: Option<String>,
}

fn clipboard_target<'a>(
    state: &'a NativeProjectState,
    request: &NativeClipboardRequest,
) -> Result<&'a MountedEditorBinding, String> {
    let binding = state
        .editor_bindings
        .get(&request.pane)
        .ok_or_else(|| "clipboard completion targets an unmounted editor".to_owned())?;
    validate_clipboard_identity(
        state.project.window,
        state.project.session,
        binding,
        request,
    )?;
    Ok(binding)
}

fn validate_clipboard_identity(
    live_window: WindowCapability,
    live_project_session: ProjectSessionCapability,
    binding: &MountedEditorBinding,
    request: &NativeClipboardRequest,
) -> Result<(), String> {
    if live_window != request.capability {
        return Err("clipboard completion targets a stale window capability".to_owned());
    }
    if live_project_session != request.project_session {
        return Err("clipboard completion targets a stale project session".to_owned());
    }
    if binding.view() != request.view || binding.session() != request.editor_session {
        return Err("clipboard completion targets a stale editor session".to_owned());
    }
    Ok(())
}

fn apply_completed_cut(
    adapter: &EditorIcedAdapter,
    binding: &MountedEditorBinding,
    request: &NativeClipboardRequest,
    write_result: Result<(), String>,
) -> Result<Option<ClipboardMutation>, String> {
    if let Err(error) = write_result {
        let _ = binding.restore_focus();
        return Err(error);
    }
    if let Err(error) = adapter.execute(
        request.editor_session.clone(),
        EditorCommandOrigin::new(request.view),
        AdapterEditorCommand::new(
            request.revision,
            EditorCommandKind::DeleteRange {
                range: request.selection,
            },
        ),
    ) {
        let _ = binding.restore_focus();
        return Err(error.to_string());
    }
    let revision = adapter
        .revision(request.editor_session.clone())
        .map_err(|error| error.to_string())?;
    let presentation_error = binding
        .refresh()
        .and_then(|_| binding.restore_focus())
        .err()
        .map(|error| error.to_string());
    Ok(Some(ClipboardMutation {
        editor_session: request.editor_session.clone(),
        revision,
        active_style: adapter
            .active_style(request.editor_session.clone(), request.view)
            .map_err(|error| error.to_string())?,
        presentation_error,
        feedback: None,
    }))
}

fn apply_completed_paste(
    adapter: &EditorIcedAdapter,
    binding: &MountedEditorBinding,
    request: &NativeClipboardRequest,
    source: &UntrustedClipboardContent,
) -> Result<Option<ClipboardMutation>, String> {
    let before = adapter
        .revision(request.editor_session.clone())
        .map_err(|error| error.to_string())?;
    let paste = match request.intent {
        MountedEditorClipboardIntent::Paste => adapter.paste_untrusted_at(
            request.editor_session.clone(),
            request.view,
            request.selection,
            request.revision,
            source,
        ),
        MountedEditorClipboardIntent::PasteWithoutFormatting => adapter.paste_untrusted_plain_at(
            request.editor_session.clone(),
            request.view,
            request.selection,
            request.revision,
            source,
        ),
        _ => return Err("clipboard read completion has the wrong intent".to_owned()),
    }
    .map_err(|error| {
        let _ = binding.restore_focus();
        error.to_string()
    })?;
    let revision = adapter
        .revision(request.editor_session.clone())
        .map_err(|error| error.to_string())?;
    let presentation_error = binding
        .refresh()
        .and_then(|_| binding.restore_focus())
        .err()
        .map(|error| error.to_string());
    if revision == before {
        if let Some(error) = presentation_error {
            return Err(error);
        }
        return Ok(None);
    }
    Ok(Some(ClipboardMutation {
        editor_session: request.editor_session.clone(),
        revision,
        active_style: adapter
            .active_style(request.editor_session.clone(), request.view)
            .map_err(|error| error.to_string())?,
        presentation_error,
        feedback: paste_feedback(paste.omitted_images(), paste.unsafe_content_removed()),
    }))
}

fn paste_feedback(omitted_images: usize, unsafe_content_removed: bool) -> Option<String> {
    match (omitted_images, unsafe_content_removed) {
        (0, false) => None,
        (images, false) => Some(format!(
            "Pasted text; omitted {images} unsupported image{}.",
            if images == 1 { "" } else { "s" }
        )),
        (0, true) => Some("Pasted supported content; unsafe content was removed.".to_owned()),
        (images, true) => Some(format!(
            "Pasted supported content; removed unsafe content and omitted {images} image{}.",
            if images == 1 { "" } else { "s" }
        )),
    }
}

fn set_link_command(selection: EditorSelection, target: Option<String>) -> EditorCommandKind {
    EditorCommandKind::SetLink {
        range: selection,
        target,
    }
}

fn derived_comment_id(
    document: parchmint_domain::DocumentId,
    revision: EditorRevision,
    ordinal: u64,
) -> CommentId {
    let mut bytes = *document.as_bytes();
    for (slot, byte) in bytes[8..]
        .iter_mut()
        .zip(revision.value().saturating_add(1).to_be_bytes())
    {
        *slot ^= byte;
    }
    for (slot, byte) in bytes[..8].iter_mut().zip(ordinal.to_be_bytes()) {
        *slot ^= byte;
    }
    CommentId::from_bytes(bytes)
}

fn unique_comment_id(
    state: &NativeProjectState,
    document: parchmint_domain::DocumentId,
    revision: EditorRevision,
    first_ordinal: u64,
    reserved: &[CommentId],
) -> CommentId {
    let used = state
        .project
        .project_ui
        .as_ref()
        .into_iter()
        .flat_map(|project| &project.snapshot.documents)
        .flat_map(|document| &document.comments)
        .flat_map(|thread| {
            std::iter::once(thread.id).chain(thread.messages.iter().map(|message| message.id))
        })
        .collect::<BTreeSet<_>>();
    let mut ordinal = first_ordinal;
    loop {
        let candidate = derived_comment_id(document, revision, ordinal);
        if !used.contains(&candidate) && !reserved.contains(&candidate) {
            return candidate;
        }
        ordinal = ordinal.saturating_add(1);
    }
}

fn parse_comment_id(value: &str) -> Result<CommentId, String> {
    parchmint_domain::decode_stable_id(value)
        .map(CommentId::from_bytes)
        .ok_or_else(|| "comment ID is invalid".to_owned())
}

fn editor_intent_view(intent: &EditorRuntimeIntent) -> Option<ViewId> {
    match intent {
        EditorRuntimeIntent::Command { view, .. } => Some(*view),
        _ => None,
    }
}

fn local_find_matches(
    text: &str,
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
) -> Vec<crate::FindMatch> {
    let haystack = text.chars().collect::<Vec<_>>();
    let needle = query.chars().collect::<Vec<_>>();
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    (0..=haystack.len() - needle.len())
        .filter(|start| {
            haystack[*start..*start + needle.len()]
                .iter()
                .zip(&needle)
                .all(|(left, right)| {
                    if case_sensitive {
                        left == right
                    } else {
                        left.to_lowercase().eq(right.to_lowercase())
                    }
                })
        })
        .filter(|start| {
            if !whole_word {
                return true;
            }
            let before = start.checked_sub(1).and_then(|index| haystack.get(index));
            let after = haystack.get(start + needle.len());
            before.is_none_or(|character| !is_word_character(*character))
                && after.is_none_or(|character| !is_word_character(*character))
        })
        .map(|start| crate::FindMatch::new(start as u64, (start + needle.len()) as u64))
        .collect()
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Translates one indexed plain-text range back to the matching canonical
/// HTML range. The search projection inserts a space for every closing tag,
/// so its byte offsets cannot be applied directly to the canonical body.
///
/// Only ranges contained in a single text run are replaceable. Replacing a
/// match that crosses markup would discard inline formatting, so callers
/// treat those candidates as stale rather than silently changing structure.
fn canonical_body_range_for_plain_text(
    body: &str,
    plain_start: usize,
    plain_end: usize,
) -> Option<(usize, usize)> {
    let mut boundaries = vec![None];
    let mut plain_offset = 0;
    let mut in_tag = false;

    for (canonical_offset, character) in body.char_indices() {
        match character {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                plain_offset += character.len_utf8();
                boundaries.push(None);
            }
            _ if !in_tag => {
                boundaries[plain_offset] = Some(canonical_offset);
                plain_offset += character.len_utf8();
                boundaries.resize(plain_offset + 1, None);
                boundaries[plain_offset] = Some(canonical_offset + character.len_utf8());
            }
            _ => {}
        }
    }

    Some((
        boundaries.get(plain_start).copied().flatten()?,
        boundaries.get(plain_end).copied().flatten()?,
    ))
}

fn replacement_selection(
    snapshot: &parchmint_ui_api::ProjectSnapshot,
    results: &[crate::GlobalSearchResult],
    included_match_ids: &[String],
    replacement: &str,
) -> Result<ReplacementSelection, String> {
    let included = included_match_ids.iter().collect::<BTreeSet<_>>();
    if included.is_empty() {
        return Err("replacement requires at least one included match".into());
    }
    let results_by_id = results
        .iter()
        .map(|result| (result.match_id.as_str(), result))
        .collect::<BTreeMap<_, _>>();
    let mut revisions_by_document = BTreeMap::new();
    for result in results {
        revisions_by_document
            .entry(result.document_id.as_str())
            .or_insert(result.indexed_revision);
    }
    let documents_by_id = snapshot
        .documents
        .iter()
        .map(|document| (stable_id_string(document.document_id.as_bytes()), document))
        .collect::<BTreeMap<_, _>>();
    let mut ranges = BTreeMap::<String, Vec<(usize, usize, String)>>::new();
    for match_id in included {
        let result = results_by_id
            .get(match_id.as_str())
            .ok_or_else(|| "replacement contains a stale or unknown match".to_owned())?;
        let parts = match_id.split(':').collect::<Vec<_>>();
        if parts.len() != 6 || parts[0] != result.document_id || parts[2] != "Body" {
            return Err(
                "global replacement currently accepts only validated document-body matches".into(),
            );
        }
        let start = parts[3]
            .parse::<usize>()
            .map_err(|_| "replacement match start is malformed".to_owned())?;
        let end = parts[4]
            .parse::<usize>()
            .map_err(|_| "replacement match end is malformed".to_owned())?;
        let revision = parts[5]
            .parse::<u64>()
            .map_err(|_| "replacement match revision is malformed".to_owned())?;
        if revision != result.indexed_revision || start > end {
            return Err("replacement match identity is inconsistent".into());
        }
        ranges.entry(result.document_id.clone()).or_default().push((
            start,
            end,
            result.matching_text.clone(),
        ));
    }

    let mut edits = Vec::new();
    for (document_id, mut document_ranges) in ranges {
        let source = documents_by_id
            .get(&document_id)
            .ok_or_else(|| "replacement document is no longer available".to_owned())?;
        if source.revision.value()
            != revisions_by_document
                .get(document_id.as_str())
                .copied()
                .unwrap_or(u64::MAX)
        {
            return Err("replacement source changed after the search completed".into());
        }
        let mut canonical_ranges = document_ranges
            .drain(..)
            .map(|(start, end, matching_text)| {
                let (canonical_start, canonical_end) =
                    canonical_body_range_for_plain_text(&source.body, start, end).ok_or_else(
                        || {
                            "replacement match crosses document markup or is no longer valid"
                                .to_owned()
                        },
                    )?;
                let matched_body =
                    source
                        .body
                        .get(canonical_start..canonical_end)
                        .ok_or_else(|| {
                            "replacement source changed after the search completed".to_owned()
                        })?;
                if matched_body != matching_text {
                    return Err(
                        "replacement match crosses document markup or is no longer valid".into(),
                    );
                }
                Ok((canonical_start, canonical_end))
            })
            .collect::<Result<Vec<_>, String>>()?;
        canonical_ranges.sort_unstable_by(|left, right| right.cmp(left));
        for pair in canonical_ranges.windows(2) {
            if pair[1].1 > pair[0].0 {
                return Err("replacement matches overlap".into());
            }
        }
        let mut body = source.body.clone();
        for (start, end) in canonical_ranges {
            body.replace_range(start..end, replacement);
        }
        edits.push(ReplacementEdit {
            document_id: source.document_id,
            observed_revision: source.revision,
            expected_body: source.body.clone(),
            replacement_body: body,
        });
    }
    Ok(ReplacementSelection {
        label: "Global Replace".to_owned(),
        edits,
    })
}

fn launcher_surface(
    recent_projects: &[RecentProject],
    new_project: &NewProjectDraft,
    creating_project: bool,
    opening_project: bool,
    status: Option<String>,
    github_window: Option<window::Id>,
) -> Element<'static, Message> {
    container(
        container(project_chooser_content(
            recent_projects,
            new_project,
            creating_project,
            opening_project,
            status,
            false,
            github_window,
        ))
        .padding(20)
        .max_width(600)
        .height(Length::Fill),
    )
    .center_x(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn project_chooser_content(
    recent_projects: &[RecentProject],
    new_project: &NewProjectDraft,
    creating_project: bool,
    opening_project: bool,
    status: Option<String>,
    embedded: bool,
    github_window: Option<window::Id>,
) -> Element<'static, Message> {
    let mut content = if embedded {
        column![]
    } else {
        column![
            crate::icons::brand(96),
            launcher_text(
                "ParchMint",
                LAUNCHER_WORDMARK_SIZE,
                LauncherTextKind::Wordmark
            )
        ]
    }
    .spacing(16);
    if let Some(status) = status {
        content = content.push(launcher_text(
            status,
            LAUNCHER_SUBTITLE_SIZE,
            LauncherTextKind::Secondary,
        ));
    }
    if creating_project {
        let choose_destination = launcher_button("Browse…", ButtonKind::Secondary)
            .height(36)
            .width(104)
            .on_press_maybe((!opening_project).then_some(Message::ChooseNewProjectDestination));
        let create = launcher_button(
            if opening_project {
                "Creating Project…"
            } else {
                "Create and Open"
            },
            ButtonKind::Primary,
        )
        .height(36)
        .width(160)
        .on_press_maybe((!opening_project).then_some(Message::CreateProject));
        content = content.push(
            column![
                launcher_text(
                    "Create project",
                    if embedded { 18 } else { LAUNCHER_TITLE_SIZE },
                    LauncherTextKind::Primary
                ),
                column![
                    launcher_text("Title", 12, LauncherTextKind::Primary),
                    text_input("Project title", new_project.title())
                        .style(|theme, status| components::field_style(
                            components::presentation(theme),
                            components::field_interaction(status)
                        ))
                        .id(iced::widget::Id::new("new-project-title"))
                        .on_input_maybe(
                            (!opening_project).then_some(Message::NewProjectTitleChanged)
                        )
                        .on_submit_maybe((!opening_project).then_some(Message::CreateProject))
                        .padding(10)
                        .width(Length::Fill),
                    launcher_text("Project folder", 12, LauncherTextKind::Primary),
                    row![
                        text_input("Project destination", new_project.destination())
                            .style(|theme, status| components::field_style(
                                components::presentation(theme),
                                components::field_interaction(status)
                            ))
                            .on_input_maybe(
                                (!opening_project).then_some(Message::NewProjectDestinationChanged)
                            )
                            .on_submit_maybe((!opening_project).then_some(Message::CreateProject))
                            .padding(10)
                            .width(Length::Fill),
                        choose_destination
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center)
                    .width(Length::Fill),
                    row![
                        launcher_button("Cancel", ButtonKind::Secondary)
                            .height(36)
                            .width(100)
                            .on_press_maybe(
                                (!opening_project).then_some(Message::CancelNewProject)
                            ),
                        create,
                    ]
                    .spacing(12),
                ]
                .spacing(10),
            ]
            .spacing(8),
        );
    } else {
        content = content.push(launcher_text(
            "Recent projects",
            if embedded { 14 } else { LAUNCHER_TITLE_SIZE },
            LauncherTextKind::Primary,
        ));
        let mut actions = row![
            launcher_button(
                "Create Project",
                if embedded {
                    ButtonKind::Secondary
                } else {
                    ButtonKind::Primary
                }
            )
            .width(144)
            .height(36)
            .on_press_maybe((!opening_project).then_some(Message::ShowNewProject)),
            if opening_project {
                launcher_button("Opening Project…", ButtonKind::Secondary)
                    .width(128)
                    .height(36)
            } else {
                launcher_button("Open Project", ButtonKind::Secondary)
                    .width(128)
                    .height(36)
                    .on_press(Message::ChooseOpenProject)
            }
        ];
        if let Some(window) = github_window {
            actions = actions.push(
                launcher_button("Open from GitHub", ButtonKind::Secondary)
                    .height(36)
                    .on_press_maybe(
                        (!opening_project)
                            .then_some(Message::GitHub(window, github_workflow::Action::Open)),
                    ),
            );
        }
        content = content.push(
            actions
                .spacing(12)
                .height(f32::from(LAUNCHER_ACTION_ROW_HEIGHT)),
        );
        if recent_projects.is_empty() {
            content = content.push(launcher_text(
                "No recent projects yet.",
                LAUNCHER_SUBTITLE_SIZE,
                LauncherTextKind::Secondary,
            ));
        } else {
            let cards = recent_projects.iter().fold(
                column!().spacing(12).width(Length::Fill),
                |cards, project| cards.push(launcher_project_card(project, opening_project)),
            );
            content = content.push(cards);
        }
    }
    crate::motion::enter(
        format!("launcher-{creating_project}"),
        crate::scroll_gate::smooth(
            iced::widget::scrollable(content.width(Length::Fill)).height(Length::Fill),
        ),
    )
}

#[derive(Clone, Copy)]
enum LauncherTextKind {
    Wordmark,
    Primary,
    Secondary,
    Muted,
}

fn launcher_text(
    value: impl text::IntoFragment<'static>,
    size: u16,
    kind: LauncherTextKind,
) -> iced::widget::Text<'static> {
    text(value)
        .size(f32::from(size))
        .line_height(match kind {
            LauncherTextKind::Wordmark | LauncherTextKind::Primary => 1.2,
            LauncherTextKind::Secondary => 1.4,
            LauncherTextKind::Muted if size == LAUNCHER_PROJECT_PATH_SIZE => 1.35,
            LauncherTextKind::Muted => 1.2,
        })
        .font(
            if matches!(kind, LauncherTextKind::Wordmark | LauncherTextKind::Primary) {
                Font {
                    weight: font::Weight::Semibold,
                    ..Font::DEFAULT
                }
            } else {
                Font::DEFAULT
            },
        )
        .style(move |theme| {
            let palette = components::presentation(theme).palette();
            iced::widget::text::Style {
                color: Some(match kind {
                    LauncherTextKind::Wordmark => palette.accent,
                    LauncherTextKind::Primary => palette.primary_text,
                    LauncherTextKind::Secondary => palette.secondary_text,
                    LauncherTextKind::Muted => palette.muted_text,
                }),
            }
        })
}

fn launcher_button(
    label: &'static str,
    kind: ButtonKind,
) -> iced::widget::Button<'static, Message> {
    button(components::button_label(label)).style(move |theme, status| {
        components::button_style(
            components::presentation(theme),
            kind,
            components::button_interaction(status, false),
        )
    })
}

fn launcher_project_card(
    project: &RecentProject,
    opening: bool,
) -> iced::widget::Button<'static, Message> {
    let details = column![
        launcher_text(
            project.name().to_owned(),
            LAUNCHER_PROJECT_NAME_SIZE,
            LauncherTextKind::Primary
        )
        .width(Length::Fill)
        .wrapping(text::Wrapping::WordOrGlyph),
        launcher_text(
            project.path().to_owned(),
            LAUNCHER_PROJECT_PATH_SIZE,
            LauncherTextKind::Muted
        )
        .width(Length::Fill)
        .wrapping(text::Wrapping::WordOrGlyph),
        row![
            crate::icons::icon_sized(
                crate::icons::Icon::LastOpened,
                LAUNCHER_LAST_OPENED_ICON_SIZE
            ),
            launcher_text(
                format!("Opened {}", project.last_opened()),
                LAUNCHER_PROJECT_LAST_OPENED_SIZE,
                LauncherTextKind::Muted
            ),
        ]
        .spacing(6)
        .align_y(iced::alignment::Vertical::Center),
    ]
    .spacing(6)
    .width(Length::Fill);
    button(
        row![
            launcher_icon("launcher-project", LAUNCHER_PROJECT_ICON_SIZE),
            details
        ]
        .spacing(12)
        .align_y(iced::alignment::Vertical::Top),
    )
    .padding([12, 16])
    .width(Length::Fill)
    .on_press_maybe((!opening).then(|| Message::OpenRecentProject(PathBuf::from(project.path()))))
    .style(move |theme, status| {
        components::button_style(
            components::presentation(theme),
            ButtonKind::Secondary,
            components::button_interaction(status, false),
        )
    })
}

fn launcher_icon(name: &'static str, size: u16) -> iced::widget::Svg<'static> {
    if name == "launcher-project" {
        return crate::icons::icon_sized(crate::icons::Icon::Project, size);
    }
    let source =
        production_icon_svg(name).expect("launcher icon is checked into the design system");
    svg(Handle::from_memory(source.as_bytes()))
        .width(f32::from(size))
        .height(f32::from(size))
        .style(move |theme, _| iced::widget::svg::Style {
            color: Some(components::presentation(theme).palette().muted_text),
        })
}

fn legacy_project_surface(
    id: window::Id,
    project: String,
    destination: RibbonDestination,
    close_failure: Option<String>,
    status: Option<String>,
) -> Element<'static, Message> {
    let navigation = row![
        destination_button(id, "Editor", RibbonDestination::Editor),
        destination_button(id, "Cards", RibbonDestination::Cards),
        destination_button(id, "History", RibbonDestination::History),
        destination_button(id, "Recently Deleted", RibbonDestination::RecentlyDeleted),
        destination_button(id, "Export", RibbonDestination::Export),
        destination_button(id, "Settings", RibbonDestination::Settings),
    ]
    .spacing(8);
    let mut content = column![
        navigation,
        text(format!("{:?}", destination)).size(24),
        text(project).size(14),
        text("The project session is open and connected to the production service graph.").size(16),
    ]
    .spacing(20);
    if destination == RibbonDestination::Settings {
        content = content.push(
            column![
                text("System appearance").size(28),
                text("Appearance").size(20),
                text("Choose the application appearance. Project styles and export do not change."),
                button("System — Follow the operating system")
                    .on_press(Message::AppearanceSelected(AppearanceMode::System)),
                button("Light — Keep this appearance when the system changes")
                    .on_press(Message::AppearanceSelected(AppearanceMode::Light)),
                button("Dark — Keep this appearance when the system changes")
                    .on_press(Message::AppearanceSelected(AppearanceMode::Dark)),
            ]
            .spacing(10),
        );
    }
    if let Some(error) = close_failure {
        content = content.push(
            column![
                text(format!("Final save failed: {error}")).size(14),
                row![
                    button("Retry").on_press(Message::RetryClose(id)),
                    button("Cancel Close").on_press(Message::CancelClose(id)),
                ]
                .spacing(8),
            ]
            .spacing(8),
        );
    }
    if let Some(status) = status {
        content = content.push(text(status).size(14));
    }
    container(content)
        .padding(24)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn suggested_directory_name(title: &str) -> String {
    let slug = title
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let slug = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "untitled-project".to_owned()
    } else {
        slug
    }
}

fn assistant_history_answer(result: &parchmint_ui_api::AssistantWorkflowResult) -> String {
    let Some(report) = &result.check_report else {
        let mut answer = result.response.text.clone();
        if !result.response.web_citations.is_empty() {
            answer.push_str("\n\nEarlier source links (historical references):");
            for source in result.response.web_citations.iter().take(8) {
                answer.push_str(&format!(
                    "\n{}: {}",
                    source.title.chars().take(160).collect::<String>(),
                    source.url.chars().take(2048).collect::<String>()
                ));
            }
        }
        return answer;
    };
    fn limited(text: &str, max: usize) -> String {
        let mut chars = text.chars();
        let mut value = chars.by_ref().take(max).collect::<String>();
        if chars.next().is_some() {
            value.push('…');
        }
        value
    }
    const LIMIT: usize = 2_048;
    let mut answer = limited(&report.summary, 400);
    for finding in &report.findings {
        let mut section = format!("\nPrevious {:?} finding: ", finding.category);
        section.push_str(&limited(&finding.explanation, 300));
        if let Some(uncertainty) = &finding.uncertainty {
            section.push_str("\nUncertainty: ");
            section.push_str(&limited(uncertainty, 200));
        }
        for source in &finding.evidence {
            section.push_str("\nEarlier evidence from ");
            section.push_str(&limited(&source.title, 80));
            section.push_str(" (not a current citation): ");
            section.push_str(&limited(&source.text, 200));
        }
        if answer.chars().count() + section.chars().count() + 30 > LIMIT {
            answer.push_str("\nFurther findings omitted.");
            break;
        }
        answer.push_str(&section);
    }
    // Forty saved turns must remain within the provider's overall input cap,
    // including four-byte Unicode scalars and room for current evidence.
    answer
}

fn assistant_passage_matches(
    semantic: &parchmint_editor_api::SemanticDocument,
    range: crate::FindMatch,
    expected: &str,
) -> bool {
    let mut start = 0_u64;
    for block in semantic.blocks() {
        let end = start.saturating_add(block.scalar_len() as u64);
        if range.start() >= start && range.end() <= end {
            let offset = (range.start() - start) as usize;
            let length = (range.end() - range.start()) as usize;
            return block
                .text()
                .chars()
                .skip(offset)
                .take(length)
                .eq(expected.chars());
        }
        start = end.saturating_add(1);
    }
    false
}

fn mount_matches_active_document(
    active_document: Option<&str>,
    document: parchmint_domain::DocumentId,
) -> bool {
    let document = stable_id_string(document.as_bytes());
    active_document == Some(document.as_str())
}

fn mount_session_for_document(
    shared: Option<SharedEditorSession>,
    retained: &BTreeMap<parchmint_domain::DocumentId, SharedEditorSession>,
    document: parchmint_domain::DocumentId,
    load: CanonicalDocumentLoad,
) -> MountedEditorSession {
    shared
        .or_else(|| retained.get(&document).cloned())
        .map_or_else(
            || MountedEditorSession::Open(load),
            MountedEditorSession::Reuse,
        )
}

fn stable_id_bytes(value: &str) -> Result<[u8; 16], String> {
    parchmint_domain::decode_stable_id(value)
        .ok_or_else(|| "stable identifier must contain 32 hexadecimal characters".to_owned())
}

fn launcher_recent_projects(projects: Vec<PreferenceRecentProject>) -> Vec<RecentProject> {
    projects
        .into_iter()
        .map(|project| {
            RecentProject::new(
                project.name,
                project.path,
                format_last_opened(project.last_opened_unix_seconds),
            )
        })
        .collect()
}

fn format_last_opened(seconds: u64) -> String {
    if seconds == 0 {
        "at an unknown time".to_owned()
    } else {
        let days = (seconds / 86_400) as i64;
        let seconds_in_day = seconds % 86_400;
        let hour = seconds_in_day / 3_600;
        let minute = seconds_in_day % 3_600 / 60;
        let (year, month, day) = civil_date_from_unix_days(days);
        format!("on {year:04}-{month:02}-{day:02} at {hour:02}:{minute:02} UTC")
    }
}

fn civil_date_from_unix_days(days: i64) -> (i64, u64, u64) {
    // Howard Hinnant's civil-from-days transform, with Unix epoch offset.
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month as u64, day as u64)
}

fn destination_button(
    window: window::Id,
    label: &'static str,
    destination: RibbonDestination,
) -> iced::widget::Button<'static, Message> {
    button(label).on_press(Message::SelectDestination {
        window,
        destination,
    })
}

fn application_icon() -> Option<window::Icon> {
    static ICON: std::sync::OnceLock<Option<window::Icon>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
        let decoder = png::Decoder::new(std::io::Cursor::new(include_bytes!("../assets/icon.png")));
        let mut reader = decoder.read_info().ok()?;
        let mut rgba = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut rgba).ok()?;
        rgba.truncate(info.buffer_size());
        window::icon::from_rgba(rgba, info.width, info.height).ok()
    })
    .clone()
}

fn window_settings(size: (f32, f32), minimum: (u32, u32)) -> window::Settings {
    window::Settings {
        size: iced::Size::new(size.0, size.1),
        min_size: Some(iced::Size::new(minimum.0 as f32, minimum.1 as f32)),
        position: window::Position::Centered,
        exit_on_close_request: false,
        icon: application_icon(),
        ..window::Settings::default()
    }
}

fn capture_window_settings(capture: &NativeCaptureRequest) -> window::Settings {
    let (width, height) = capture.logical_size();
    window::Settings {
        size: iced::Size::new(width as f32, height as f32),
        min_size: Some(iced::Size::new(width as f32, height as f32)),
        max_size: Some(iced::Size::new(width as f32, height as f32)),
        position: window::Position::Centered,
        resizable: false,
        exit_on_close_request: false,
        icon: application_icon(),
        ..window::Settings::default()
    }
}

fn encode_capture_png(
    output_path: &std::path::Path,
    size: (u32, u32),
    rgba: Vec<u8>,
) -> Result<(), String> {
    let expected_len = usize::try_from(u64::from(size.0) * u64::from(size.1) * 4)
        .map_err(|_| "native capture dimensions exceed supported memory size".to_owned())?;
    if rgba.len() != expected_len {
        return Err(format!(
            "native capture contains {} RGBA bytes; expected {expected_len}",
            rgba.len()
        ));
    }
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(output_path)
        .map_err(|error| format!("could not create {}: {error}", output_path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, size.0, size.1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("could not encode {}: {error}", output_path.display()))?;
    writer
        .write_image_data(&rgba)
        .map_err(|error| format!("could not encode {}: {error}", output_path.display()))
}

fn strict_size_error(request: &NativeCaptureRequest, png: &NativeCapturePng) -> Option<String> {
    request
        .required_size
        .filter(|required| *required != png.physical_size)
        .map(|required| {
            format!(
                "native capture wrote {} at {}x{} pixels, but --require-size requested {}x{}",
                png.output_path.display(),
                png.physical_size.0,
                png.physical_size.1,
                required.0,
                required.1,
            )
        })
}

/// Final authorization immediately before a Research passage replacement.
fn validate_research_edit_snapshot(
    target: &parchmint_ui_api::AssistantEditProposalTarget,
    replacement: &str,
    is_research: bool,
    revision: u64,
    plain_text: &str,
) -> Result<(), String> {
    if !is_research {
        return Err("This edit can only change a document still in Research.".into());
    }
    if revision != target.revision {
        return Err("The document changed. Request a new Research edit.".into());
    }
    parchmint_assistant_core::edit_proposal::validate_replacement(replacement, &target.original)
        .map_err(|_| "The proposed replacement is invalid.")?;
    let start = usize::try_from(target.start).map_err(|_| "The passage is invalid.")?;
    let length = usize::try_from(
        target
            .end
            .checked_sub(target.start)
            .ok_or("The passage is invalid.")?,
    )
    .map_err(|_| "The passage is invalid.")?;
    if length == 0
        || length != target.original.chars().count()
        || !plain_text
            .chars()
            .skip(start)
            .take(length)
            .eq(target.original.chars())
    {
        return Err("The passage changed. Request a new Research edit.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        pin::Pin,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        task::{Context, Poll},
    };

    use iced::futures::StreamExt;
    use iced::futures::executor::block_on;
    use iced::{Settings, Size};
    use iced_test::Simulator;

    use super::*;

    static APPEARANCE_STREAM_DROPS: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn ask_mode_cannot_apply_an_older_research_proposal() {
        let project = legacy_project(PathBuf::from("/tmp/research-mode.parchmint"), 295);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let workspace = state.workspace.as_mut().unwrap();
        workspace.update(ProjectMessage::SelectAssistantTab(
            crate::AssistantDockTab::Ask,
        ));
        let thread = workspace.assistant_thread_mut(crate::AssistantDockTab::Research);
        let conversation_id = thread.id.clone();
        let mut call = parchmint_assistant_api::ToolCall {
            id: "edit".into(),
            name: "edit_research_document".into(),
            arguments: Default::default(),
        };
        call.arguments["source_id"] = "S1".into();
        call.arguments["original"] = "Mara".into();
        call.arguments["replacement"] = "Ivo".into();
        let mut result = parchmint_ui_api::AssistantWorkflowResult {
            response: parchmint_assistant_api::AssistantResponse {
                text: "Preview".into(),
                project_citations: Vec::new(),
                unverified_project_citations: Vec::new(),
                web_citations: Vec::new(),
                tool_calls: vec![call],
                usage: None,
            },
            check_report: None,
            check_report_invalid: false,
            context: Vec::new(),
            context_truncated: false,
            context_warnings: Vec::new(),
            estimated_cost_micros: None,
            estimated_period_total_micros: None,
            usage_warning: None,
            web_retrieved_at_unix_seconds: None,
            provider_binding: "fixture".into(),
            notes_derived: false,
            history_document_ids: None,
            edit_proposal_target: None,
        };
        result.edit_proposal_target = Some(parchmint_ui_api::AssistantEditProposalTarget {
            document: parchmint_domain::DocumentId::from_bytes([2; 16]),
            revision: 1,
            start: 0,
            end: 4,
            original: "Mara".into(),
        });
        thread.turns.push(crate::project_workspace::AssistantTurn {
            mode: crate::AssistantDockTab::Research,
            question: "Edit".into(),
            result,
        });
        let _ = NativeDesktop::apply_research_edit(window, state, &conversation_id, 0);
        let thread = state
            .workspace
            .as_ref()
            .unwrap()
            .assistant_thread(crate::AssistantDockTab::Research)
            .unwrap();
        assert!(thread.turns[0].result.edit_proposal_target.is_some());
        assert!(thread.error.is_none());
    }

    #[test]
    fn research_apply_revalidates_section_revision_and_exact_passage() {
        let target = parchmint_ui_api::AssistantEditProposalTarget {
            document: parchmint_domain::DocumentId::from_bytes([2; 16]),
            revision: 7,
            start: 2,
            end: 6,
            original: "Mara".into(),
        };
        assert!(validate_research_edit_snapshot(&target, "Ivo", true, 7, "A Mara story").is_ok());
        assert!(
            validate_research_edit_snapshot(&target, "Ivo", false, 7, "A Mara story")
                .unwrap_err()
                .contains("Research")
        );
        assert!(
            validate_research_edit_snapshot(&target, "Ivo", true, 8, "A Mara story")
                .unwrap_err()
                .contains("document changed")
        );
        assert!(
            validate_research_edit_snapshot(&target, "Ivo", true, 7, "A Nora story")
                .unwrap_err()
                .contains("passage changed")
        );
        assert!(
            validate_research_edit_snapshot(&target, "line\nnext", true, 7, "A Mara story")
                .is_err()
        );
    }

    #[test]
    fn assistant_passage_validation_uses_scalar_offsets_and_exact_text() {
        use parchmint_editor_api::{BlockId, SemanticBlock, SemanticBlockKind, SemanticDocument};
        let document = SemanticDocument::new(vec![
            SemanticBlock::new(
                BlockId::from_bytes([1; 16]),
                SemanticBlockKind::Paragraph,
                None,
                "🌊a",
                vec![],
            ),
            SemanticBlock::new(
                BlockId::from_bytes([2; 16]),
                SemanticBlockKind::Paragraph,
                None,
                "  élan",
                vec![],
            ),
        ]);
        assert!(assistant_passage_matches(
            &document,
            crate::FindMatch::new(5, 9),
            "élan"
        ));
        assert!(!assistant_passage_matches(
            &document,
            crate::FindMatch::new(5, 9),
            "else"
        ));
        assert!(!assistant_passage_matches(
            &document,
            crate::FindMatch::new(1, 5),
            "a\n  "
        ));
    }

    #[test]
    fn assistant_history_keeps_validated_findings_without_reusing_source_ids() {
        use parchmint_assistant_api::{
            AssistantResponse, CheckCategory, CheckFinding, CheckReport, ContextPassage,
            ProjectSection,
        };
        let source = ContextPassage {
            source_id: "S1".into(),
            document_id: "document".into(),
            document_revision: 1,
            section: ProjectSection::Lore,
            title: "Keeper".into(),
            anchor: None,
            text: "Mara holds the key.".into(),
            original: None,
        };
        let mut result = parchmint_ui_api::AssistantWorkflowResult {
            response: AssistantResponse {
                text: "One issue".into(),
                project_citations: vec![],
                unverified_project_citations: vec![],
                web_citations: vec![],
                tool_calls: vec![],
                usage: None,
            },
            check_report: Some(CheckReport {
                summary: "One issue".into(),
                scope: None,
                findings: vec![CheckFinding {
                    matched_decision_id: None,
                    category: CheckCategory::ObjectsPossession,
                    explanation: "The owner differs.".into(),
                    uncertainty: Some("A transfer may explain it.".into()),
                    evidence: [source.clone(), source],
                }],
            }),
            check_report_invalid: false,
            context: vec![],
            context_truncated: false,
            context_warnings: vec![],
            estimated_cost_micros: None,
            estimated_period_total_micros: None,
            usage_warning: None,
            web_retrieved_at_unix_seconds: None,
            provider_binding: "fixture".into(),
            notes_derived: false,
            history_document_ids: None,
            edit_proposal_target: None,
        };
        let history = assistant_history_answer(&result);
        assert!(history.contains("ObjectsPossession"));
        assert!(history.contains("The owner differs."));
        assert!(history.contains("A transfer may explain it."));
        assert!(history.contains("Mara holds the key."));
        assert!(!history.contains("S1"));
        assert!(history.chars().count() <= 2_048);
        result.check_report.as_mut().unwrap().summary = "🌊".repeat(2_000);
        let long_summary_history = assistant_history_answer(&result);
        assert!(long_summary_history.contains("The owner differs."));
        assert_eq!(
            long_summary_history.matches("Mara holds the key.").count(),
            2
        );
        assert!(long_summary_history.chars().count() <= 2_048);
    }

    #[test]
    fn focus_decorations_do_not_restore_maximized_windows_outside_linux() {
        use iced_test::runtime::{Action, window::Action as WindowAction};

        for maximized in [false, true] {
            let id = window::Id::unique();
            let mut stream =
                iced_test::runtime::task::into_stream(focus_window_decorations(id, maximized))
                    .expect("decoration task");
            assert!(matches!(
                block_on(stream.next()),
                Some(Action::Window(WindowAction::ToggleDecorations(actual))) if actual == id
            ));
            if cfg!(target_os = "linux") && maximized {
                assert!(matches!(
                    block_on(stream.next()),
                    Some(Action::Window(WindowAction::Maximize(actual, false))) if actual == id
                ));
                assert!(matches!(
                    block_on(stream.next()),
                    Some(Action::Window(WindowAction::Maximize(actual, true))) if actual == id
                ));
            }
            assert!(block_on(stream.next()).is_none());
        }
    }

    #[test]
    fn cancelling_export_picker_preserves_the_native_destination() {
        let project = legacy_project(PathBuf::from("/tmp/export.parchmint"), 218);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        install_fixture_workspace(&mut desktop, window);
        let path = PathBuf::from("/tmp/manuscript.html");
        let _ = desktop.update(Message::ExportDestinationChosen {
            window,
            result: Ok(Some(parchmint_platform_api::UntrustedPathSelection::new(
                path.clone(),
            ))),
        });
        let _ = desktop.update(Message::ExportDestinationChosen {
            window,
            result: Ok(None),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        assert_eq!(state.export_destination.as_ref().unwrap().as_path(), path);
        let export = state.workspace.as_ref().unwrap().export();
        assert_eq!(export.destination(), Some("/tmp/manuscript.html"));
        assert!(export.can_start());
    }

    #[test]
    fn notification_drawer_keeps_the_latest_bounded_session_history() {
        let mut notifications = Vec::new();
        for index in 0..52 {
            append_workspace_notification(
                &mut notifications,
                WorkspaceNotification::information(format!("Update {index}")),
            );
        }

        assert_eq!(notifications.len(), 50);
        assert_eq!(
            notifications.first().map(|entry| entry.message.as_str()),
            Some("Update 2")
        );
        assert_eq!(
            notifications.last().map(|entry| entry.message.as_str()),
            Some("Update 51")
        );
    }

    #[test]
    fn required_notification_survives_overflow_and_deduplicates() {
        let mut notifications = Vec::new();
        append_workspace_notification(
            &mut notifications,
            WorkspaceNotification::action_required("document-1", "Breaks weren't added"),
        );
        for index in 0..60 {
            append_workspace_notification(
                &mut notifications,
                WorkspaceNotification::information(format!("Update {index}")),
            );
        }
        append_workspace_notification(
            &mut notifications,
            WorkspaceNotification::action_required("document-1", "Breaks weren't added"),
        );
        assert_eq!(notifications.len(), 50);
        assert_eq!(
            notifications
                .iter()
                .filter(|entry| entry.requires_acknowledgement)
                .count(),
            1
        );
        assert!(notifications.last().unwrap().requires_acknowledgement);
        append_workspace_notification(
            &mut notifications,
            WorkspaceNotification::action_required("document-2", "Breaks weren't added"),
        );
        assert_eq!(
            notifications
                .iter()
                .filter(|entry| entry.requires_acknowledgement)
                .count(),
            2
        );
    }

    #[test]
    fn transient_notifications_expire_but_errors_remain_in_the_drawer() {
        let mut information = WorkspaceNotification::information("Saved project");
        information.expires_at = Some(Instant::now() - Duration::from_secs(1));
        let mut error = WorkspaceNotification::error("Disk full");
        error.expires_at = information.expires_at;
        let mut notifications = vec![information, error];

        expire_workspace_notifications(&mut notifications, Instant::now());

        assert!(matches!(
            notifications.as_slice(),
            [WorkspaceNotification {
                message,
                kind: NotificationKind::Error,
                expires_at: None,
                ..
            }] if message == "Disk full"
        ));
    }

    #[test]
    fn dismissing_one_notification_keeps_other_drawer_entries() {
        let first = WorkspaceNotification::information("Created chapter");
        let first_id = first.id;
        let second = WorkspaceNotification::error("Could not save project");
        let second_id = second.id;
        let mut notifications = vec![first, second];

        dismiss_workspace_notification(&mut notifications, first_id);

        assert!(notifications.iter().all(|entry| entry.id != first_id));
        assert!(notifications.iter().any(|entry| entry.id == second_id));
    }

    #[test]
    fn notifications_are_limited_to_durable_structural_changes() {
        assert_eq!(
            project_effect_notification(&ProjectEffect::CreateNamedSnapshot("Draft one".into())),
            Some("Created milestone")
        );
        assert_eq!(
            project_effect_notification(&ProjectEffect::CommitNodeTitle {
                node_id: "chapter-one".into(),
                title: "Chapter one".into(),
            }),
            None
        );
    }

    #[test]
    fn project_timer_tracks_spelling_inspector_and_notification_deadlines() {
        let project = legacy_project(PathBuf::from("/tmp/timer.parchmint"), 220);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        let start = Instant::now();
        assert_eq!(state.next_timer_deadline(), None);
        let mut notification = WorkspaceNotification::error("Retry available");
        notification.expires_at = Some(start + Duration::from_secs(5));
        state.notifications.push(notification);
        state.deferred_inspector_commits.schedule(
            ProjectEffect::CommitNodeTitle {
                node_id: "chapter".into(),
                title: "Changed title".into(),
            },
            start,
        );
        let view = ViewId::from_bytes([7; 16]);
        state.pending_spellchecks.insert(view, start);
        assert_eq!(state.next_timer_deadline(), Some(start));
        state.pending_spellchecks.clear();
        assert_eq!(
            state.next_timer_deadline(),
            Some(start + INSPECTOR_COMMIT_DELAY)
        );
        state
            .deferred_inspector_commits
            .take_due(start + INSPECTOR_COMMIT_DELAY);
        assert_eq!(
            state.next_timer_deadline(),
            Some(start + Duration::from_secs(5))
        );
        expire_workspace_notifications(&mut state.notifications, start + Duration::from_secs(5));
        assert_eq!(
            state.notifications.len(),
            1,
            "errors remain available in the drawer"
        );
        assert_eq!(
            state.next_timer_deadline(),
            None,
            "expired banners must not keep waking a clean window"
        );
    }

    #[test]
    fn notification_drawer_can_be_opened_and_cleared_without_persisting_project_state() {
        let project = legacy_project(PathBuf::from("/tmp/notifications.parchmint"), 219);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        append_workspace_notification(
            &mut state.notifications,
            WorkspaceNotification::information("Created milestone"),
        );

        let _ = desktop.update(Message::ToggleNotificationDrawer { window });
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(state.notification_drawer_open);
        assert_eq!(state.notifications.len(), 1);

        let notification_id = state.notifications[0].id;
        let _ = desktop.update(Message::DismissNotification {
            window,
            notification_id,
        });
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(!state.notification_drawer_open);
        assert!(state.notifications.is_empty());

        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        append_workspace_notification(
            &mut state.notifications,
            WorkspaceNotification::information("Created milestone"),
        );

        let _ = desktop.update(Message::ClearNotifications { window });
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(!state.notification_drawer_open);
        assert!(state.notifications.is_empty());
    }

    #[test]
    fn failed_draft_transfer_keeps_text_and_requires_current_explicit_discard() {
        let project = legacy_project(PathBuf::from("/tmp/failed-draft.parchmint"), 282);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let editor = state.workspace.as_mut().unwrap().editor_mut();
        let scratch = editor.new_scratch(EditorPane::Primary);
        editor.edit_scratch(
            &scratch,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('A')),
        );
        editor.promote_scratch(&scratch, "document", "Draft");
        editor.format_scratch("document", crate::FormattingCommand::Bold);
        editor.take_initial_prose("document");
        let view = editor.pane(EditorPane::Primary).view();
        let generation = editor.pane(EditorPane::Primary).mount_generation();
        let _ = desktop.update(Message::DraftMounted {
            window,
            pane: EditorPane::Primary,
            document: "document".into(),
            view,
            mount_generation: generation,
            attempt: 0,
        });
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        let editor = state.workspace.as_mut().unwrap().editor_mut();
        assert_eq!(editor.scratch("document").unwrap().text(), "A");
        assert!(editor.scratch_is_pending("document"));
        assert!(editor.initial_prose_pending("document"));
        assert_eq!(editor.draft_transfer_attempt("document"), Some(1));
        assert_eq!(editor.take_scratch_formats("document").len(), 1);
        editor.take_initial_prose("document");
        let _ = desktop.update(Message::ProjectEffectFinished {
            window,
            mutation: None,
            opening_document: Some(("document".into(), 0)),
            result: Err(ProjectRuntimeError::InvalidEffect("late initial failure")),
        });
        let _ = desktop.update(Message::EditorEffectFinished {
            window,
            mutation: None,
            target: Some((EditorPane::Primary, generation)),
            draft_mount: Some(("document".into(), 1)),
            result: Err(ProjectRuntimeError::InvalidEffect("duplicate failure")),
        });
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        assert!(state.notifications.is_empty());
        state
            .workspace
            .as_mut()
            .unwrap()
            .editor_mut()
            .rearm_initial_prose("document");
        fail_draft_transfer(state, "document", 2, true);
        let original_notice = state.notifications[0].id;
        let _ = desktop.update(Message::DraftMounted {
            window,
            pane: EditorPane::Primary,
            document: "document".into(),
            view,
            mount_generation: generation,
            attempt: 2,
        });
        let _ = desktop.update(Message::ClearNotifications { window });
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        assert_eq!(state.notifications.len(), 1);
        state.workspace.as_mut().unwrap().editor_mut().edit_scratch(
            "document",
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('B')),
        );
        let _ = desktop.update(Message::DismissNotification {
            window,
            notification_id: original_notice,
        });
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .editor()
                .scratch("document")
                .is_some()
        );
        let updated_notice = state.notifications[0].id;
        assert_ne!(updated_notice, original_notice);
        let _ = desktop.update(Message::DismissNotification {
            window,
            notification_id: updated_notice,
        });
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        let editor = state.workspace.as_ref().unwrap().editor();
        assert!(editor.scratch("document").is_none());
        assert!(!editor.scratch_is_pending("document"));
    }

    #[test]
    fn completed_project_change_and_failure_leave_appropriate_notifications() {
        let project = legacy_project(PathBuf::from("/tmp/notification-results.parchmint"), 220);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let ticket = ProjectMutationTicket {
            effect: ProjectEffect::CreateNamedSnapshot("Draft one".to_owned()),
            history_action: None,
            synopsis_commit: None,
        };
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        state.project_mutations.active = Some(ticket.clone());

        let _ = desktop.after_persistent_mutation_terminal(
            window,
            PersistentMutationTerminal::ProjectSucceeded(ticket),
            None,
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(matches!(
            state.notifications.last(),
            Some(WorkspaceNotification {
                message,
                kind: NotificationKind::Information,
                ..
            }) if message == "Created milestone"
        ));

        let _ = desktop.after_persistent_mutation_terminal(
            window,
            PersistentMutationTerminal::OpaqueFailed(OpaqueMutationToken {
                kind: OpaqueMutationKind::HistoryReinitialize,
                sequence: 1,
            }),
            Some("History could not be repaired".to_owned()),
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(matches!(
            state.notifications.last(),
            Some(WorkspaceNotification {
                message,
                kind: NotificationKind::Error,
                expires_at: Some(_),
                ..
            }) if message == "History could not be repaired"
        ));
        let _ = desktop.update(Message::AutosaveTick(
            Instant::now() + Duration::from_secs(6),
        ));
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert!(
            matches!(
                state.notifications.as_slice(),
                [WorkspaceNotification {
                    kind: NotificationKind::Error,
                    expires_at: None,
                    ..
                }]
            ),
            "error history remains after the banner expires"
        );
    }

    #[test]
    fn project_surface_undo_shortcut_uses_the_project_mutation_lane() {
        let project = legacy_project(PathBuf::from("/tmp/project-undo.parchmint"), 221);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        install_fixture_workspace(&mut desktop, window);
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        state.shell.focus(crate::FocusTarget::Explorer);

        let _ = desktop.activate_shortcut(window, "edit.undo");

        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(matches!(
            state
                .project_mutations
                .active
                .as_ref()
                .map(|ticket| &ticket.effect),
            Some(ProjectEffect::UndoProject)
        ));
    }

    struct DropCountingAppearanceStream;

    impl iced::futures::Stream for DropCountingAppearanceStream {
        type Item = Message;

        fn poll_next(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Option<Message>> {
            Poll::Pending
        }
    }

    impl Drop for DropCountingAppearanceStream {
        fn drop(&mut self) {
            APPEARANCE_STREAM_DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn drop_counting_appearance_stream() -> iced::futures::stream::BoxStream<'static, Message> {
        Box::pin(DropCountingAppearanceStream)
    }

    #[test]
    fn native_capture_counts_target_draws_and_propagates_application_failures() {
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let target = launcher_window(&desktop);
        desktop.capture = Some(NativeCaptureState {
            request: NativeCaptureRequest::new(
                NativeCaptureTarget::Launcher,
                ResolvedAppearance::Light,
                std::env::temp_dir().join(format!("parchmint-settled-{}.png", std::process::id())),
            )
            .unwrap(),
            window: Some(target),
            window_opened: false,
            workspace_loaded: false,
            destination_applied: false,
            settled_frames: 0,
            screenshot_requested: false,
        });
        let _ = desktop.capture_after_settled_frame(target);
        assert_eq!(desktop.capture.as_ref().unwrap().settled_frames, 0);
        desktop.capture.as_mut().unwrap().window_opened = true;
        let _ = desktop.update(Message::CaptureWake);
        assert_eq!(desktop.capture.as_ref().unwrap().settled_frames, 0);
        let _ = desktop.capture_after_settled_frame(window::Id::unique());
        assert_eq!(desktop.capture.as_ref().unwrap().settled_frames, 0);
        for _ in 0..2 {
            let _ = desktop.capture_after_settled_frame(target);
            assert!(!desktop.capture.as_ref().unwrap().screenshot_requested);
        }
        let _ = desktop.capture_after_settled_frame(target);
        assert!(desktop.capture.as_ref().unwrap().screenshot_requested);
        let completion = Arc::clone(&desktop.capture.as_ref().unwrap().request.completion);
        desktop.status = Some(DesktopStatus::Error("editor failed to load".to_owned()));
        let _ = desktop.capture_after_settled_frame(target);
        assert!(desktop.capture.is_none());
        assert!(
            matches!(completion.lock().unwrap().as_ref(), Some(Err(error)) if error == "editor failed to load")
        );
    }

    #[test]
    fn native_capture_routes_after_workspace_restore_and_waits_for_pending_data() {
        for destination in [RibbonDestination::Settings, RibbonDestination::GlobalSearch] {
            let project = legacy_project(PathBuf::from("/tmp/capture-routing.parchmint"), 217);
            let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
                appearance: ResolvedAppearance::Light,
                appearance_mode: AppearanceMode::System,
                recent_projects: Vec::new(),
                projects: vec![project.clone()],
                locked_project: None,
                capture: Some(
                    NativeCaptureRequest::new(
                        NativeCaptureTarget::Project(destination),
                        ResolvedAppearance::Light,
                        std::env::temp_dir().join(format!(
                            "parchmint-routing-{}-{destination:?}.png",
                            std::process::id()
                        )),
                    )
                    .unwrap(),
                ),
                callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
            });
            let window = desktop.project_windows[&project.window];
            let state = install_fixture_workspace(&mut desktop, window);
            state.workspace = Some(Box::new(ProjectWorkspace::from_snapshot(
                &ProjectSnapshot {
                    project: parchmint_domain::Project::new(
                        parchmint_domain::ProjectId::from_bytes([1; 16]),
                    ),
                    documents: Vec::new(),
                    document_summaries: Vec::new(),
                    styles_css: String::new(),
                },
            )));
            let snapshot = state
                .workspace
                .as_ref()
                .unwrap()
                .workspace_snapshot(state.shell.layout(), RibbonDestination::Editor);
            let capture = desktop.capture.as_mut().unwrap();
            capture.window_opened = true;
            capture.workspace_loaded = false;
            let _ = desktop.capture_after_settled_frame(window);
            assert!(!desktop.capture.as_ref().unwrap().destination_applied);
            let _ = desktop.update(Message::WorkspaceLoaded {
                window,
                result: Ok(Some(snapshot)),
            });
            let _ = desktop.capture_after_settled_frame(window);
            let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
                panic!("project")
            };
            assert_eq!(
                state.shell.destination(),
                if destination == RibbonDestination::GlobalSearch {
                    RibbonDestination::Editor
                } else {
                    destination
                }
            );
            if destination == RibbonDestination::GlobalSearch {
                assert!(state.shell.global_search_is_open());
                assert_eq!(
                    state.workspace.as_ref().unwrap().sidebar_surface(),
                    crate::SidebarSurface::GlobalSearch
                );
            }
            let ticket = state
                .workspace
                .as_mut()
                .unwrap()
                .begin_task(ProjectTask::PersistWorkspace);
            for _ in 0..3 {
                let _ = desktop.capture_after_settled_frame(window);
            }
            assert_eq!(desktop.capture.as_ref().unwrap().settled_frames, 0);
            let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
                panic!("project")
            };
            assert!(state.workspace.as_mut().unwrap().accept_completion(
                ProjectTaskCompletion::for_ticket(ticket, ProjectTaskPayload::WorkspacePersisted)
            ));
            for _ in 0..3 {
                let _ = desktop.capture_after_settled_frame(window);
            }
            assert!(desktop.capture.as_ref().unwrap().screenshot_requested);
        }
    }

    #[test]
    fn native_capture_request_requires_a_new_absolute_png_path() {
        let relative = NativeCaptureRequest::new(
            NativeCaptureTarget::Launcher,
            ResolvedAppearance::Light,
            PathBuf::from("capture.png"),
        );
        assert!(relative.is_err());

        let path = std::env::temp_dir().join(format!(
            "parchmint-native-capture-request-{}.png",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let request = NativeCaptureRequest::new(
            NativeCaptureTarget::Launcher,
            ResolvedAppearance::Dark,
            path.clone(),
        )
        .expect("fresh absolute PNG path is authorized");
        assert_eq!(request.settled_frames, 3);
        assert!(std::fs::File::create(&path).is_ok());
        assert!(
            NativeCaptureRequest::new(
                NativeCaptureTarget::Launcher,
                ResolvedAppearance::Dark,
                path.clone(),
            )
            .is_err()
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn launcher_recent_rows_wrap_full_names_and_paths_and_disable_while_opening() {
        let project = RecentProject::new(
            "A Long Journey Through the Mountains and Across the Sea",
            "/Projects/manuscripts/a-very-long-project-directory-without-spaces/novel.parchmint",
            "today",
        );
        for opening in [false, true] {
            let mut simulator = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(360.0, 300.0),
                launcher_project_card(&project, opening),
            );
            let name = simulator.find(project.name()).unwrap().bounds();
            let path = simulator.find(project.path()).unwrap().bounds();
            let opened = simulator.find("Opened today").unwrap().bounds();
            assert!(name.height > f32::from(LAUNCHER_PROJECT_NAME_SIZE) * 1.2);
            assert!(path.height > f32::from(LAUNCHER_PROJECT_PATH_SIZE) * 1.35);
            assert!(name.y + name.height <= path.y);
            assert!(path.y + path.height <= opened.y);
            assert!(path.x + path.width <= 360.0);
            simulator.click(project.name()).unwrap();
            let messages = simulator.into_messages().collect::<Vec<_>>();
            if opening {
                assert!(messages.is_empty());
            } else {
                assert!(
                    matches!(&messages[..], [Message::OpenRecentProject(path)] if path == std::path::Path::new(project.path()))
                );
            }
        }
    }

    #[test]
    fn project_creation_supports_enter_and_blocks_submission_while_pending() {
        let mut draft = NewProjectDraft::default();
        draft.set_title("Northbound");
        draft.set_destination("/Projects/Northbound");
        draft.set_author(Some("A. Writer".to_owned()));
        for opening in [false, true] {
            let mut simulator = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(900.0, 620.0),
                launcher_surface(&[], &draft, true, opening, None, None),
            );
            assert!(simulator.find("Browse…").is_ok());
            simulator.click("Northbound").unwrap();
            simulator.tap_key(iced::keyboard::key::Named::Enter);
            let messages = simulator.into_messages().collect::<Vec<_>>();
            if opening {
                assert!(messages.is_empty());
            } else {
                assert!(matches!(&messages[..], [Message::CreateProject]));
            }
        }
    }

    #[test]
    fn native_capture_preserves_clamped_dimensions_unless_strict_size_is_requested() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-native-capture-size-{}.png",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut request = NativeCaptureRequest::new(
            NativeCaptureTarget::Launcher,
            ResolvedAppearance::Light,
            path.clone(),
        )
        .expect("fresh output path");
        request
            .configure_viewport((960, 540), 1)
            .expect("scale one viewport");
        assert_eq!(request.requested_physical_size(), (960, 540));
        let png = NativeCapturePng {
            output_path: path,
            physical_size: (1920, 1013),
        };
        assert!(strict_size_error(&request, &png).is_none());
        request
            .require_size(Some((2880, 1800)))
            .expect("strict dimensions");
        assert!(
            strict_size_error(&request, &png)
                .expect("strict mismatch")
                .contains("1920x1013")
        );
    }

    #[cfg(feature = "interaction-harness")]
    #[test]
    fn harness_snapshot_initializes_enabled_control_styles_before_drawing() {
        let mut harness = NativeDesktopHarness::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::Light,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        })
        .unwrap();
        harness
            .resize(HarnessWindow::Launcher, 640.0, 480.0)
            .unwrap();
        let stem =
            std::env::temp_dir().join(format!("parchmint-enabled-controls-{}", std::process::id()));
        let path = stem.with_file_name(format!(
            "{}-tiny-skia.png",
            stem.file_name().unwrap().to_str().unwrap()
        ));
        let _ = std::fs::remove_file(&path);
        harness.snapshot(HarnessWindow::Launcher, &stem).unwrap();
        let file = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
        let mut reader = png::Decoder::new(file).read_info().unwrap();
        let mut rgba = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut rgba).unwrap();
        let accent = ParchMintTheme::new(ResolvedAppearance::Light)
            .palette()
            .accent
            .into_rgba8();
        assert!(
            rgba[..info.buffer_size()]
                .chunks_exact(4)
                .filter(|pixel| **pixel == accent)
                .count()
                > 100,
            "the enabled Create Project button must use its primary color, not disabled styling"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn native_capture_encoder_writes_rgba_png_without_replacing_a_file() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-native-capture-encoder-{}.png",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        encode_capture_png(&path, (1, 1), vec![12, 34, 56, 255]).expect("encode one RGBA pixel");
        let file = std::io::BufReader::new(File::open(&path).expect("open encoded PNG"));
        let mut decoder = png::Decoder::new(file);
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().expect("read PNG info");
        let mut bytes = vec![0; reader.output_buffer_size().expect("PNG output size")];
        let frame = reader.next_frame(&mut bytes).expect("read PNG frame");
        assert_eq!((frame.width, frame.height), (1, 1));
        assert_eq!(&bytes[..frame.buffer_size()], &[12, 34, 56, 255]);
        assert!(encode_capture_png(&path, (1, 1), vec![0, 0, 0, 255]).is_err());
        let _ = std::fs::remove_file(path);
    }

    struct RecordingCallbacks {
        resume: bool,
        open_result: Mutex<Option<NativeProjectOpenResult>>,
        created_projects: Mutex<Vec<NativeNewProjectRequest>>,
        closed: Mutex<Vec<PathBuf>>,
        close_results: Mutex<Vec<Result<(), String>>>,
        created: Mutex<Vec<WindowCapability>>,
        destroyed: Mutex<Vec<WindowCapability>>,
        system_appearances: Mutex<Vec<ResolvedAppearance>>,
        system_appearance_result: Mutex<Result<Option<ResolvedAppearance>, String>>,
    }

    impl RecordingCallbacks {
        fn opening(result: NativeProjectOpenResult) -> Self {
            Self {
                resume: false,
                open_result: Mutex::new(Some(result)),
                created_projects: Mutex::new(Vec::new()),
                closed: Mutex::new(Vec::new()),
                close_results: Mutex::new(vec![Ok(())]),
                created: Mutex::new(Vec::new()),
                destroyed: Mutex::new(Vec::new()),
                system_appearances: Mutex::new(Vec::new()),
                system_appearance_result: Mutex::new(Ok(None)),
            }
        }
    }

    impl NativeDesktopCallbacks for RecordingCallbacks {
        fn resume_last_project(&self) -> bool {
            self.resume
        }
        fn open_project(&self, _project: PathBuf) -> Result<NativeProjectOpenResult, String> {
            self.open_result
                .lock()
                .expect("open result mutex poisoned")
                .take()
                .ok_or_else(|| "no open result configured".to_owned())
        }

        fn close_project(&self, project: PathBuf) -> Result<(), String> {
            self.closed
                .lock()
                .expect("closed projects mutex poisoned")
                .push(project);
            self.close_results
                .lock()
                .expect("close results mutex poisoned")
                .pop()
                .unwrap_or(Ok(()))
        }

        fn create_project(
            &self,
            request: NativeNewProjectRequest,
        ) -> Result<NativeProjectOpenResult, String> {
            self.created_projects
                .lock()
                .expect("created projects mutex poisoned")
                .push(request);
            self.open_result
                .lock()
                .expect("open result mutex poisoned")
                .take()
                .ok_or_else(|| "no create result configured".to_owned())
        }

        fn project_window_created(&self, window: WindowCapability) {
            self.created
                .lock()
                .expect("created windows mutex poisoned")
                .push(window);
        }

        fn project_window_destroyed(&self, window: WindowCapability) {
            self.destroyed
                .lock()
                .expect("destroyed windows mutex poisoned")
                .push(window);
        }

        fn system_appearance_changed(
            &self,
            appearance: ResolvedAppearance,
        ) -> Result<Option<ResolvedAppearance>, String> {
            self.system_appearances
                .lock()
                .expect("system appearance mutex poisoned")
                .push(appearance);
            self.system_appearance_result
                .lock()
                .expect("system appearance result mutex poisoned")
                .clone()
        }
    }

    fn launcher_window(desktop: &NativeDesktop) -> window::Id {
        desktop
            .windows
            .iter()
            .find_map(|(id, native)| matches!(native, NativeWindow::Launcher).then_some(*id))
            .expect("launcher window")
    }

    fn click_and_update(desktop: &mut NativeDesktop, window: window::Id, label: &str) {
        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(window),
        );
        simulator.click(label).expect("rendered action");
        for message in simulator.into_messages() {
            let _ = desktop.update(message);
        }
    }

    fn type_into_and_update(
        desktop: &mut NativeDesktop,
        window: window::Id,
        placeholder: &str,
        value: &str,
    ) {
        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(window),
        );
        simulator.click(placeholder).expect("rendered text input");
        assert_ne!(simulator.typewrite(value), event::Status::Ignored);
        for message in simulator.into_messages() {
            let _ = desktop.update(message);
        }
    }

    fn complete_task(desktop: &mut NativeDesktop, task: Task<Message>) {
        let Some(stream) = iced_test::runtime::task::into_stream(task) else {
            return;
        };
        let actions = block_on(stream.collect::<Vec<_>>());
        for action in actions {
            if let iced_test::runtime::Action::Output(message) = action {
                // Window-open actions wait for a platform acknowledgement that
                // headless Iced deliberately does not synthesize. The output
                // itself is the callback completion under test; route it into
                // the real desktop and leave native window actions to the
                // production event loop.
                let _ = desktop.update(message);
            }
        }
    }

    fn native_close_actions(task: Task<Message>) -> (Vec<window::Id>, usize) {
        let Some(stream) = iced_test::runtime::task::into_stream(task) else {
            return (Vec::new(), 0);
        };
        let mut closed = Vec::new();
        let mut exits = 0;
        for action in block_on(stream.collect::<Vec<_>>()) {
            match action {
                iced_test::runtime::Action::Window(iced_test::runtime::window::Action::Close(
                    window,
                )) => closed.push(window),
                iced_test::runtime::Action::Exit => exits += 1,
                _ => {}
            }
        }
        (closed, exits)
    }

    fn legacy_project(path: PathBuf, window_id: u64) -> NativeProjectWindow {
        NativeProjectWindow {
            project: path,
            window: WindowCapability::new(window_id, 1),
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(window_id),
            project_ui: None,
            editor: None,
        }
    }

    fn install_fixture_workspace(
        desktop: &mut NativeDesktop,
        window: window::Id,
    ) -> &mut NativeProjectState {
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        state.workspace = Some(Box::new(ProjectWorkspace::from_fixture(
            crate::ProjectFixture::Explorer,
        )));
        state.as_mut()
    }

    #[test]
    fn assistant_model_catalog_matches_settings_draft_and_rejects_previous_provider() {
        let project = legacy_project(PathBuf::from("/tmp/model-draft.parchmint"), 291);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let settings = state.workspace.as_mut().unwrap().assistant_settings_mut();
        let saved = settings.saved_profile.clone();
        let (previous_generation, _) = settings
            .begin_model_catalog(true, false, Instant::now())
            .unwrap();
        settings.profile.provider = parchmint_preferences::AssistantProvider::Anthropic;
        settings.profile.model.clear();
        settings.dirty = true;
        let draft = settings.profile.clone();
        let (generation, _) = settings
            .begin_model_catalog(true, false, Instant::now())
            .unwrap();

        let _ = desktop.update(Message::AssistantModelsFinished {
            window,
            session: project.session,
            generation: previous_generation,
            profile: saved.clone(),
            result: Ok(vec!["previous-provider-model".into()]),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        assert!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .assistant_settings()
                .models
                .is_empty()
        );

        let _ = desktop.update(Message::AssistantModelsFinished {
            window,
            session: project.session,
            generation,
            profile: draft.clone(),
            result: Ok(vec!["claude-choice".into()]),
        });
        let _ = desktop.update(Message::ProjectSurface {
            window,
            message: ProjectSurfaceMessage::Project(ProjectMessage::SetAssistantModel(
                "claude-choice".into(),
            )),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        let settings = state.workspace.as_ref().unwrap().assistant_settings();
        assert_eq!(settings.models_profile.as_ref(), Some(&settings.profile));
        assert_eq!(settings.profile.model, "claude-choice");
        assert_eq!(settings.saved_profile, saved);
        assert!(settings.dirty);
        assert!(!settings.busy);
        assert!(settings.models_error.is_none());
    }

    #[test]
    fn assistant_model_save_completion_preserves_newer_settings_draft() {
        let project = legacy_project(PathBuf::from("/tmp/model-save.parchmint"), 292);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let settings = state.workspace.as_mut().unwrap().assistant_settings_mut();
        let expected = settings.saved_profile.clone();
        settings.profile.model = "newer-draft-model".into();
        settings.dirty = true;
        let (generation, _) = settings
            .begin_model_catalog(false, false, Instant::now())
            .unwrap();
        let mut saved = expected.clone();
        saved.model = "selected-model".into();

        let _ = desktop.update(Message::AssistantModelsFinished {
            window,
            session: project.session,
            generation,
            profile: expected.clone(),
            result: Ok(vec!["other-model".into(), "selected-model".into()]),
        });
        let _ = desktop.update(Message::ProjectSurface {
            window,
            message: ProjectSurfaceMessage::Project(ProjectMessage::ChooseAssistantModel(
                "selected-model".into(),
            )),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        let settings = state.workspace.as_ref().unwrap().assistant_settings();
        assert!(
            settings.busy,
            "chat selection saves immediately despite a dirty settings draft"
        );
        assert_eq!(settings.profile.model, "newer-draft-model");
        assert_eq!(settings.saved_profile, expected);

        let _ = desktop.update(Message::AssistantModelSelected {
            window,
            session: project.session,
            expected,
            result: Ok(saved.clone()),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        let settings = state.workspace.as_ref().unwrap().assistant_settings();
        assert_eq!(settings.saved_profile, saved);
        assert_eq!(settings.profile.model, "newer-draft-model");
        assert_eq!(
            settings.models.first().map(String::as_str),
            Some("selected-model")
        );
        assert!(settings.dirty);
        assert!(!settings.busy);
    }

    #[test]
    fn stale_proposal_completion_keeps_usage_warning() {
        use parchmint_assistant_api::{
            CheckCategory, CheckFinding, CheckScope, ContextPassage, ProjectSection,
        };
        let project = legacy_project(PathBuf::from("/tmp/stale-proposal.parchmint"), 283);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let workspace = state.workspace.as_mut().unwrap();
        let tab = crate::AssistantDockTab::Check;
        workspace.update(ProjectMessage::SelectAssistantTab(tab));
        let thread = workspace.assistant_thread_mut(tab);
        let conversation_id = thread.id.clone();
        let document = parchmint_domain::DocumentId::from_bytes([2; 16]);
        let passage = ContextPassage {
            source_id: "S1".into(),
            document_id: stable_id_string(document.as_bytes()),
            document_revision: 1,
            section: ProjectSection::Manuscript,
            title: "Draft".into(),
            anchor: Some("text:0:4".into()),
            text: "Mara".into(),
            original: None,
        };
        let origin = crate::project_workspace::AssistantEditOrigin {
            turn: 0,
            finding: 0,
            evidence: 0,
            scope: CheckScope {
                target: "missing".into(),
                evidence_scope: None,
                excluded: vec![],
                selection_only: false,
            },
            finding_snapshot: CheckFinding {
                category: CheckCategory::Other,
                explanation: "Review".into(),
                uncertainty: None,
                evidence: [passage.clone(), passage],
                matched_decision_id: None,
            },
            session: None,
        };
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Ask,
            id: 1,
            prompt: "Propose edit".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            note_origin: None,
            edit_origin: Some(origin),
        });
        let result = parchmint_ui_api::AssistantWorkflowResult {
            response: parchmint_assistant_api::AssistantResponse {
                text: "Ivo".into(),
                project_citations: vec![],
                unverified_project_citations: vec![],
                web_citations: vec![],
                tool_calls: vec![],
                usage: None,
            },
            check_report: None,
            check_report_invalid: false,
            context: vec![],
            context_truncated: false,
            context_warnings: vec![],
            estimated_cost_micros: None,
            estimated_period_total_micros: None,
            usage_warning: Some("The reservation remains held.".into()),
            web_retrieved_at_unix_seconds: None,
            provider_binding: "fixture".into(),
            notes_derived: false,
            history_document_ids: None,
            edit_proposal_target: Some(parchmint_ui_api::AssistantEditProposalTarget {
                document,
                revision: 1,
                start: 0,
                end: 4,
                original: "Mara".into(),
            }),
        };
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: project.window,
            session: project.session,
            tab,
            conversation_id: conversation_id.clone(),
            request_id: 1,
            result: Ok(result),
        });
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        let thread = state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_thread_by_id_mut(tab, &conversation_id)
            .unwrap();
        assert!(thread.edit_proposal.is_none());
        assert!(
            thread
                .error
                .as_deref()
                .unwrap()
                .contains("reservation remains held")
        );
    }

    #[test]
    fn assistant_completion_stays_with_its_conversation_and_deleted_work_is_ignored() {
        let project = legacy_project(PathBuf::from("/tmp/assistant-conversations.parchmint"), 281);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let workspace = state.workspace.as_mut().unwrap();
        let tab = crate::AssistantDockTab::Ask;
        workspace.update(ProjectMessage::SelectAssistantTab(tab));
        let thread = workspace.assistant_thread_mut(tab);
        let first_id = thread.id.clone();
        thread.draft = "First question".into();
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Ask,
            id: 1,
            prompt: "First question".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            note_origin: None,
            edit_origin: None,
        });
        workspace.update(ProjectMessage::NewAssistantConversation(tab));
        let second = workspace.assistant_thread_mut(tab);
        second.draft = "Second draft".into();
        let second_id = second.id.clone();
        second.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Ask,
            id: 1,
            prompt: "Second question".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            note_origin: None,
            edit_origin: None,
        });
        let result = || {
            Ok(parchmint_ui_api::AssistantWorkflowResult {
                check_report: None,
                check_report_invalid: false,
                response: parchmint_assistant_api::AssistantResponse {
                    text: "First answer".into(),
                    project_citations: Vec::new(),
                    unverified_project_citations: Vec::new(),
                    web_citations: Vec::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                },
                context: Vec::new(),
                context_truncated: false,
                context_warnings: Vec::new(),
                estimated_cost_micros: None,
                estimated_period_total_micros: None,
                usage_warning: None,
                web_retrieved_at_unix_seconds: None,
                provider_binding: "fixture".into(),
                notes_derived: false,
                history_document_ids: None,
                edit_proposal_target: None,
            })
        };
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: project.window,
            session: project.session,
            tab,
            conversation_id: first_id.clone(),
            request_id: 1,
            result: result(),
        });
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        let workspace = state.workspace.as_mut().unwrap();
        assert_eq!(workspace.assistant_thread(tab).unwrap().id, second_id);
        assert_eq!(
            workspace.assistant_thread(tab).unwrap().draft,
            "Second draft"
        );
        assert_eq!(
            workspace
                .assistant_thread(tab)
                .unwrap()
                .pending
                .as_ref()
                .unwrap()
                .prompt,
            "Second question"
        );
        workspace.update(ProjectMessage::SelectAssistantConversation {
            tab,
            id: first_id.clone(),
        });
        assert_eq!(workspace.assistant_thread(tab).unwrap().turns.len(), 1);
        let cancelled = Arc::new(AtomicBool::new(false));
        workspace.assistant_thread_mut(tab).pending =
            Some(crate::project_workspace::AssistantPending {
                mode: crate::AssistantDockTab::Ask,
                id: 2,
                prompt: "Pending".into(),
                cancelled: cancelled.clone(),
                note_origin: None,
                edit_origin: None,
            });
        workspace.update(ProjectMessage::BeginAssistantConversationDelete(tab));
        workspace.update(ProjectMessage::ConfirmAssistantConversationDelete {
            tab,
            conversation_id: first_id.clone(),
        });
        assert!(cancelled.load(Ordering::Acquire));
        assert!(
            workspace
                .assistant_thread_by_id_mut(tab, &first_id)
                .is_none()
        );
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: project.window,
            session: project.session,
            tab,
            conversation_id: first_id.clone(),
            request_id: 2,
            result: result(),
        });
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        assert!(
            state
                .workspace
                .as_mut()
                .unwrap()
                .assistant_thread_by_id_mut(tab, &first_id)
                .is_none()
        );
    }

    #[test]
    fn closing_window_cancels_a_pending_plan_sign_in() {
        let project = legacy_project(PathBuf::from("/tmp/plan-close.parchmint"), 281);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
        install_fixture_workspace(&mut desktop, window)
            .workspace
            .as_mut()
            .unwrap()
            .assistant_settings_mut()
            .plan_cancel = Some(token.clone());
        let _ = desktop.close_window(window);
        assert!(token.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn global_disconnect_refreshes_other_windows_after_origin_closed() {
        let origin = legacy_project(PathBuf::from("/tmp/plan-origin.parchmint"), 282);
        let other = legacy_project(PathBuf::from("/tmp/plan-other.parchmint"), 283);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![origin.clone(), other.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let origin_window = desktop.project_windows[&origin.window];
        let other_window = desktop.project_windows[&other.window];
        let expected = parchmint_preferences::AssistantPreferences {
            authentication: parchmint_preferences::AssistantAuthentication::ChatGptPlan,
            chatgpt_credential_reference: Some("test-connection".into()),
            ..Default::default()
        };
        desktop.assistant_preferences = expected.clone();
        let state = install_fixture_workspace(&mut desktop, other_window);
        state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_settings_mut()
            .saved_profile = expected.clone();
        desktop.windows.remove(&origin_window);
        let mut disconnected = expected.clone();
        disconnected.chatgpt_credential_reference = None;
        let _ = desktop.update(Message::AssistantPlanFinished {
            retry: false,
            expected,
            window: origin_window,
            session: origin.session,
            edit_generation: 0,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            profile: Some(disconnected.clone()),
            result: Box::new(Err(
                "Remote revocation failed; local connection removed".into()
            )),
        });
        assert_eq!(desktop.assistant_preferences, disconnected);
        let NativeWindow::Project(state) = &desktop.windows[&other_window] else {
            panic!("project")
        };
        assert!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .assistant_settings()
                .saved_profile
                .chatgpt_credential_reference
                .is_none()
        );
        assert!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .assistant_settings()
                .plan_requests_blocked
        );
    }

    #[test]
    fn assistant_rejects_stale_results_and_cancellation_keeps_the_draft() {
        let project = legacy_project(PathBuf::from("/tmp/assistant-test.parchmint"), 280);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let workspace = state.workspace.as_mut().unwrap();
        workspace.update(ProjectMessage::SelectAssistantTab(
            crate::AssistantDockTab::Ask,
        ));
        let thread = workspace.assistant_thread_mut(crate::AssistantDockTab::Ask);
        let conversation_id = thread.id.clone();
        thread.draft = "Original question".into();
        let old_preview = thread.progress.clone();
        old_preview.lock().unwrap().push_str("unfinished answer");
        let cancelled = Arc::new(AtomicBool::new(false));
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Ask,
            id: 5,
            prompt: thread.draft.clone(),
            cancelled: cancelled.clone(),
            note_origin: None,
            edit_origin: None,
        });
        let result = || {
            Ok(parchmint_ui_api::AssistantWorkflowResult {
                check_report: None,
                check_report_invalid: false,
                response: parchmint_assistant_api::AssistantResponse {
                    text: "Answer".into(),
                    project_citations: Vec::new(),
                    unverified_project_citations: Vec::new(),
                    web_citations: Vec::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                },
                context: Vec::new(),
                context_truncated: false,
                context_warnings: Vec::new(),
                estimated_cost_micros: None,
                estimated_period_total_micros: None,
                usage_warning: None,
                web_retrieved_at_unix_seconds: None,
                provider_binding: "fixture-provider".into(),
                notes_derived: false,
                history_document_ids: None,
                edit_proposal_target: None,
            })
        };
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: WindowCapability::new(280, 99),
            session: project.session,
            tab: crate::AssistantDockTab::Ask,
            conversation_id: conversation_id.clone(),
            request_id: 5,
            result: result(),
        });
        let state = desktop.windows.get_mut(&window).unwrap();
        let NativeWindow::Project(state) = state else {
            panic!("project")
        };
        assert!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .assistant_thread(crate::AssistantDockTab::Ask)
                .unwrap()
                .pending
                .is_some()
        );
        let _ = desktop.update(Message::ProjectSurface {
            window,
            message: ProjectSurfaceMessage::Project(ProjectMessage::CancelAssistant {
                tab: crate::AssistantDockTab::Ask,
                conversation_id: conversation_id.clone(),
            }),
        });
        assert!(cancelled.load(Ordering::Acquire));
        old_preview.lock().unwrap().push_str(" late text");
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: project.window,
            session: project.session,
            tab: crate::AssistantDockTab::Ask,
            conversation_id: conversation_id.clone(),
            request_id: 5,
            result: result(),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        let thread = state
            .workspace
            .as_ref()
            .unwrap()
            .assistant_thread(crate::AssistantDockTab::Ask)
            .unwrap();
        assert_eq!(thread.draft, "Original question");
        assert!(thread.turns.is_empty());
        assert!(thread.progress.lock().unwrap().is_empty());

        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        let thread = state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_thread_mut(crate::AssistantDockTab::Ask);
        thread.draft = "Newer draft".into();
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Ask,
            id: 6,
            prompt: "Submitted question".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            note_origin: None,
            edit_origin: None,
        });
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: project.window,
            session: project.session,
            tab: crate::AssistantDockTab::Ask,
            conversation_id: conversation_id.clone(),
            request_id: 6,
            result: Err("Timeout".into()),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        let workspace = state.workspace.as_ref().unwrap();
        let thread = workspace
            .assistant_thread(crate::AssistantDockTab::Ask)
            .unwrap();
        assert_eq!(thread.draft, "Newer draft");
        assert!(
            thread
                .interrupted_prompts
                .contains(&"Submitted question".to_owned())
        );
        assert!(
            workspace.assistant_conversation_snapshot().threads[0]
                .interrupted_prompts
                .contains(&"Submitted question".to_owned())
        );
        // The author may type the same question again while the first answer runs.
        // Completion must never erase that new draft, even when the strings match.
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).unwrap() else {
            panic!("project")
        };
        let thread = state
            .workspace
            .as_mut()
            .unwrap()
            .assistant_thread_mut(crate::AssistantDockTab::Ask);
        thread.draft = "Repeated question".into();
        thread.pending = Some(crate::project_workspace::AssistantPending {
            mode: crate::AssistantDockTab::Ask,
            id: 7,
            prompt: "Repeated question".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            note_origin: None,
            edit_origin: None,
        });
        let _ = desktop.update(Message::AssistantFinished {
            window,
            capability: project.window,
            session: project.session,
            tab: crate::AssistantDockTab::Ask,
            conversation_id,
            request_id: 7,
            result: result(),
        });
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        let thread = state
            .workspace
            .as_ref()
            .unwrap()
            .assistant_thread(crate::AssistantDockTab::Ask)
            .unwrap();
        assert_eq!(thread.draft, "Repeated question");
        assert_eq!(thread.turns.len(), 1);
    }

    #[test]
    fn failed_research_download_releases_the_mutation_lane_and_keeps_the_draft() {
        let project = legacy_project(PathBuf::from("/tmp/research-failure.parchmint"), 282);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let workspace = state.workspace.as_mut().unwrap();
        workspace.update(ProjectMessage::BeginManualResearchImport);
        workspace.update(ProjectMessage::SetResearchImportTitle("Archive".into()));
        workspace.update(ProjectMessage::SetResearchSourceUrl(
            "https://example.com/file.pdf".into(),
        ));
        workspace.update(ProjectMessage::SetResearchImportForm(
            crate::ResearchImportForm::Original,
        ));
        let effect = workspace
            .update(ProjectMessage::ConfirmResearchImport)
            .pop()
            .unwrap();
        let ticket = ProjectMutationTicket {
            effect,
            history_action: None,
            synopsis_commit: None,
        };
        state.project_mutations.enqueue(ticket.clone());
        assert_eq!(state.project_mutations.start_next(), Some(ticket.clone()));
        let _ = desktop.finish_project_effect(
            window,
            Some(ticket),
            None,
            Err(ProjectRuntimeError::ResearchNotStarted(
                "Download failed.".into(),
            )),
        );
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        assert!(!state.project_mutations.blocks_close());
        let draft = state.workspace.as_ref().unwrap().research_import().unwrap();
        assert!(!draft.pending);
        assert_eq!(draft.title, "Archive");
        assert_eq!(draft.error.as_deref(), Some("Download failed."));
    }

    #[test]
    fn assistant_note_is_created_once_at_the_captured_revision() {
        let project = legacy_project(PathBuf::from("/tmp/assistant-note.parchmint"), 281);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let selection = EditorSelection::new(0.into(), 5.into());
        let (adapter, binding, request) = clipboard_fixture(
            "<p>Harbor words</p>",
            selection,
            MountedEditorClipboardIntent::Copy,
        );
        let document = parchmint_domain::DocumentId::from_bytes([53; 16]);
        state.project.editor = Some(adapter.clone());
        state.editor_bindings.insert(EditorPane::Primary, binding);
        state
            .mounted_documents
            .insert(EditorPane::Primary, document);
        state
            .workspace
            .as_mut()
            .unwrap()
            .editor_mut()
            .update(crate::EditorMessage::OpenTab {
                pane: EditorPane::Primary,
                tab: crate::TabSpec::new(stable_id_string(document.as_bytes()), "Harbor"),
            });
        let origin = crate::project_workspace::AssistantNoteOrigin {
            document,
            session: request.editor_session.clone(),
            view: request.view,
            revision: request.revision,
            selection,
        };
        let created =
            NativeDesktop::create_assistant_note(state, &origin, "Check the harbor").unwrap();
        let projection =
            block_on(adapter.project(request.editor_session.clone(), EditorRevision::from(1)))
                .unwrap();
        assert_eq!(projection.comments().len(), 1);
        assert_eq!(
            stable_id_string(projection.comments()[0].id.as_bytes()),
            created
        );
        assert!(NativeDesktop::create_assistant_note(state, &origin, "Do not duplicate").is_err());
        assert_eq!(
            block_on(adapter.project(request.editor_session.clone(), EditorRevision::from(1)))
                .unwrap()
                .comments()
                .len(),
            1
        );
    }

    #[test]
    fn clicking_navigation_while_project_menu_is_open_applies_both_actions() {
        let project = legacy_project(PathBuf::from("/tmp/project-menu-click.parchmint"), 254);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        install_fixture_workspace(&mut desktop, window);
        desktop.project_chooser = Some(window);
        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(1280.0, 720.0),
            desktop.view(window),
        );
        simulator
            .click(crate::HarnessTarget::Ribbon(RibbonDestination::Settings).id())
            .expect("Settings remains clickable outside the project menu");
        let messages = simulator.into_messages().collect::<Vec<_>>();
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::CloseProjectChooser))
        );
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Message::ProjectSurface {
                    message: ProjectSurfaceMessage::Navigate(RibbonDestination::Settings),
                    ..
                }
            )),
            "{messages:?}"
        );
        for message in messages {
            let _ = desktop.update(message);
        }
        assert!(desktop.project_chooser.is_none());
    }

    #[test]
    fn clicking_the_project_title_while_its_menu_is_open_closes_it() {
        let project = legacy_project(PathBuf::from("/tmp/project-menu-toggle.parchmint"), 255);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        install_fixture_workspace(&mut desktop, window);
        desktop.project_chooser = Some(window);
        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(1280.0, 720.0),
            desktop.view(window),
        );
        simulator
            .click(crate::HarnessTarget::ProjectMenu.id())
            .expect("the title remains clickable while its menu is open");
        let messages = simulator.into_messages().collect::<Vec<_>>();
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::CloseProjectChooser))
        );
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                Message::ProjectSurface {
                    message: ProjectSurfaceMessage::ShowProjectChooser,
                    ..
                }
            )),
            "the same title click must not reopen the chooser"
        );
        for message in messages {
            let _ = desktop.update(message);
        }
        assert!(desktop.project_chooser.is_none());
    }

    #[test]
    fn pane_focus_preserves_all_sidebar_layouts() {
        let project = legacy_project(PathBuf::from("/tmp/writing-focus.parchmint"), 222);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        for (explorer, inspector) in [(true, true), (true, false), (false, true), (false, false)] {
            let state = install_fixture_workspace(&mut desktop, window);
            state.shell.layout_mut().set_explorer_visible(explorer);
            state.shell.layout_mut().set_inspector_visible(inspector);
            let pane = state.workspace.as_ref().unwrap().editor().focused_pane();
            for expected in [Some(pane), None] {
                let _ = desktop.update_project_surface(
                    window,
                    ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Workspace(
                        crate::EditorMessage::TogglePaneFocus(pane),
                    )),
                );
                let NativeWindow::Project(state) = &desktop.windows[&window] else {
                    unreachable!()
                };
                assert_eq!(
                    state.workspace.as_ref().unwrap().editor().expanded_pane(),
                    expected
                );
                assert_eq!(
                    (
                        state.shell.layout().explorer_is_visible(),
                        state.shell.layout().inspector_is_visible()
                    ),
                    (explorer, inspector)
                );
            }
        }
    }

    #[test]
    fn locked_project_open_remains_a_distinct_successful_result() {
        let project = PathBuf::from("/tmp/locked.parchmint");
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks,
        });

        let _ = desktop.update(Message::ProjectOpenFinished {
            project: project.clone(),
            result: Ok(NativeProjectOpenResult::Locked),
        });

        let expected = format!("Project is already open: {}", project.display());
        assert_eq!(desktop.status.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn unavailable_project_open_has_specific_feedback() {
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks,
        });

        let _ = desktop.update(Message::ProjectOpenFinished {
            project: PathBuf::from("/tmp/unavailable.parchmint"),
            result: Err(NativeTaskOutcome::Unavailable),
        });

        assert_eq!(
            desktop.status.as_deref(),
            Some("Project opening is currently unavailable.")
        );
    }

    #[test]
    fn old_session_save_completion_does_not_change_the_current_mutation() {
        let project = legacy_project(PathBuf::from("/tmp/stale-save.parchmint"), 151);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let ticket = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "chapter".to_owned(),
                title: "Current title".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let state = install_fixture_workspace(&mut desktop, window);
        state.project_mutations.active = Some(ticket.clone());
        state.autosave.save_in_flight = true;
        state
            .workspace
            .as_mut()
            .expect("fixture workspace")
            .update(ProjectMessage::StartSave(2));

        let _ = desktop.update(Message::SaveFinished {
            window,
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(999),
            purpose: SavePurpose::ProjectMutation(ticket.clone()),
            result: Err(NativeTaskOutcome::StaleSession),
        });

        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert!(matches!(
            state.workspace.as_ref().expect("workspace").save().state(),
            crate::SaveState::Saving { .. }
        ));
        assert_eq!(state.project_mutations.active, Some(ticket));
        assert!(state.project_mutations.failed_effect.is_none());
        assert!(state.project_mutations.failed_save.is_none());
        assert!(state.project_mutations.blocks_close());
        assert!(state.autosave.save_in_flight);
        assert!(desktop.status.is_none());
    }

    #[test]
    fn generic_save_failure_keeps_retry_and_close_state() {
        let project = legacy_project(PathBuf::from("/tmp/failed-save.parchmint"), 152);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let ticket = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "chapter".to_owned(),
                title: "Current title".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let state = install_fixture_workspace(&mut desktop, window);
        state.project_mutations.active = Some(ticket.clone());
        state.autosave.save_in_flight = true;
        state.autosave.close_after_save = true;
        desktop.closing_windows.insert(window);

        let _ = desktop.update(Message::SaveFinished {
            window,
            session: project.session,
            purpose: SavePurpose::ProjectMutation(ticket.clone()),
            result: Err(NativeTaskOutcome::Failed {
                message: "disk full".to_owned(),
            }),
        });

        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert_eq!(state.project_mutations.failed_save, Some(ticket));
        assert!(matches!(
            state.workspace.as_ref().expect("workspace").save().state(),
            crate::SaveState::Error(ref error) if error == "disk full"
        ));
        assert!(!desktop.closing_windows.contains(&window));
        assert_eq!(
            desktop
                .close_failures
                .get(&project.window)
                .map(String::as_str),
            Some("disk full")
        );
    }

    #[test]
    fn current_session_stale_save_becomes_unavailable_and_remains_retryable() {
        let project = legacy_project(PathBuf::from("/tmp/unavailable-save.parchmint"), 154);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let ticket = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "chapter".to_owned(),
                title: "Current title".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let state = install_fixture_workspace(&mut desktop, window);
        state.project_mutations.active = Some(ticket.clone());
        state.autosave.save_in_flight = true;

        let _ = desktop.update(Message::SaveFinished {
            window,
            session: project.session,
            purpose: SavePurpose::ProjectMutation(ticket.clone()),
            result: Err(NativeTaskOutcome::StaleSession),
        });

        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert_eq!(state.project_mutations.failed_save, Some(ticket));
        assert!(matches!(
            state.workspace.as_ref().expect("workspace").save().state(),
            crate::SaveState::Error(ref error)
                if error == "Project saving is currently unavailable."
        ));
        assert_eq!(
            desktop.status.as_deref(),
            Some("Project saving is currently unavailable.")
        );
    }

    #[test]
    fn stale_recovery_accept_releases_its_mutation_and_can_retry() {
        let project = legacy_project(PathBuf::from("/tmp/canceled-accept.parchmint"), 155);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let ticket = {
            let workspace = state.workspace.as_mut().expect("fixture workspace");
            workspace.begin_session(project.session.generation(), 1);
            workspace.update(ProjectMessage::SetContentState(
                crate::ContentState::Recovery,
            ));
            workspace.update(ProjectMessage::AcceptRecovery);
            workspace.begin_task(ProjectTask::AcceptRecovery)
        };
        let mutation = state
            .opaque_mutations
            .begin(OpaqueMutationKind::RecoveryAccept);
        state.opaque_mutations.active = Some(PendingOpaqueMutation {
            token: mutation,
            prior_projects: 0,
            launch: Arc::new(|_| Task::none()),
        });

        let _ = desktop.update(Message::RecoveryAccepted {
            window,
            session: project.session,
            ticket,
            mutation: Some(mutation),
            result: Err(NativeTaskOutcome::StaleSession),
        });

        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        assert!(!state.opaque_mutations.blocks_close());
        let workspace = state.workspace.as_mut().expect("workspace");
        assert_eq!(workspace.content_state(), &crate::ContentState::Recovery);
        assert!(!workspace.recovery().is_resolving());
        assert_eq!(
            workspace.update(ProjectMessage::RetryRecovery),
            vec![ProjectEffect::ReconcileRecovery]
        );
        assert!(desktop.status.is_none());
    }

    #[test]
    fn stale_recovery_discard_releases_its_mutation_and_can_retry() {
        let project = legacy_project(PathBuf::from("/tmp/canceled-discard.parchmint"), 156);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let ticket = {
            let workspace = state.workspace.as_mut().expect("fixture workspace");
            workspace.begin_session(project.session.generation(), 1);
            workspace.update(ProjectMessage::SetContentState(
                crate::ContentState::Recovery,
            ));
            workspace.update(ProjectMessage::DiscardRecovery);
            workspace.begin_task(ProjectTask::DiscardRecovery)
        };
        let mutation = state
            .opaque_mutations
            .begin(OpaqueMutationKind::RecoveryDiscard);
        state.opaque_mutations.active = Some(PendingOpaqueMutation {
            token: mutation,
            prior_projects: 0,
            launch: Arc::new(|_| Task::none()),
        });

        let _ = desktop.update(Message::RecoveryDiscarded {
            window,
            session: project.session,
            ticket,
            mutation: Some(mutation),
            result: Err(NativeTaskOutcome::StaleSession),
        });

        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        assert!(!state.opaque_mutations.blocks_close());
        let workspace = state.workspace.as_mut().expect("workspace");
        assert_eq!(workspace.content_state(), &crate::ContentState::Recovery);
        assert!(!workspace.recovery().is_resolving());
        assert_eq!(
            workspace.update(ProjectMessage::RetryRecovery),
            vec![ProjectEffect::ReconcileRecovery]
        );
        assert!(desktop.status.is_none());
    }

    #[test]
    fn recovery_unavailable_activates_a_workspace_with_no_open_tabs() {
        let project = legacy_project(PathBuf::from("/tmp/no-recovery.parchmint"), 153);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let generation = project.session.generation();
        let workspace = state.workspace.as_mut().expect("fixture workspace");
        // This reducer fixture has no project ports; document mounting is
        // covered by the production restart flows.
        for pane in [EditorPane::Primary, EditorPane::Companion] {
            let documents = workspace
                .editor()
                .pane(pane)
                .tabs()
                .iter()
                .map(|tab| tab.id().to_owned())
                .collect::<Vec<_>>();
            for document_id in documents {
                workspace
                    .editor_mut()
                    .update(crate::EditorMessage::CloseTab { pane, document_id });
            }
        }
        workspace.begin_session(generation, 1);
        let ticket = workspace.begin_recovery_reconciliation();

        let _ = desktop.update(Message::RecoveryReconciled {
            window,
            session: project.session,
            ticket,
            result: Err(NativeTaskOutcome::Unavailable),
        });

        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert_eq!(
            state.workspace.as_ref().expect("workspace").content_state(),
            &crate::ContentState::Ready
        );
        assert!(desktop.status.is_none());
    }

    #[test]
    fn rendered_launcher_creation_flow_submits_callback_request_and_opens_project() {
        let destination = std::env::temp_dir().join(format!(
            "parchmint-native-flow-create-{}",
            std::process::id()
        ));
        let project = legacy_project(destination.clone(), 41);
        let callbacks = Arc::new(RecordingCallbacks::opening(
            NativeProjectOpenResult::Opened(project.clone()),
        ));
        let (mut desktop, _boot) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });
        let launcher = launcher_window(&desktop);

        click_and_update(&mut desktop, launcher, "Create Project");
        type_into_and_update(&mut desktop, launcher, "Project title", "Flow Novel");
        type_into_and_update(
            &mut desktop,
            launcher,
            "Project destination",
            destination.to_str().expect("temporary path is UTF-8"),
        );

        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(launcher),
        );
        simulator
            .click("Create and Open")
            .expect("rendered creation submit");
        let messages = simulator.into_messages().collect::<Vec<_>>();
        assert_eq!(messages.len(), 1);
        let create_task = desktop.update(messages.into_iter().next().expect("submit message"));
        complete_task(&mut desktop, create_task);

        assert_eq!(
            callbacks
                .created_projects
                .lock()
                .expect("created projects mutex poisoned")
                .as_slice(),
            [NativeNewProjectRequest {
                title: "Flow Novel".to_owned(),
                destination: destination.clone(),
                author: None,
            }]
        );
        assert!(!desktop.creating_project);
        assert!(desktop.project_windows.contains_key(&project.window));
        let project_window = desktop.project_windows[&project.window];
        let mut project_surface = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(project_window),
        );
        assert!(
            project_surface
                .find(destination.to_str().expect("UTF-8 path"))
                .is_ok()
        );
    }

    #[test]
    fn rendered_recent_project_flow_shows_pending_then_locked_and_missing_feedback() {
        let existing = std::env::temp_dir().join(format!(
            "parchmint-native-flow-recent-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&existing).expect("temporary recent project directory");
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _boot) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: vec![PreferenceRecentProject::new(
                "Existing recent",
                existing.to_string_lossy(),
                0,
            )],
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks,
        });
        let launcher = launcher_window(&desktop);

        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(launcher),
        );
        simulator
            .click("Existing recent")
            .expect("recent card action");
        let open_task = desktop.update(
            simulator
                .into_messages()
                .next()
                .expect("recent card message"),
        );
        assert!(desktop.opening_project);
        {
            let mut pending_surface = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(900.0, 620.0),
                desktop.view(launcher),
            );
            assert!(pending_surface.find("Opening Project…").is_ok());
            pending_surface.click("Create Project").unwrap();
            pending_surface.click("Existing recent").unwrap();
            assert_eq!(pending_surface.into_messages().count(), 0);
        }
        complete_task(&mut desktop, open_task);
        let expected_locked = format!("Project is already open: {}", existing.display());
        {
            let mut locked_surface = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(900.0, 620.0),
                desktop.view(launcher),
            );
            assert!(locked_surface.find(expected_locked.as_str()).is_ok());
        }

        let missing = existing.with_file_name(format!(
            "parchmint-native-flow-missing-{}",
            std::process::id()
        ));
        desktop.launcher.add_recent_project(
            "Missing recent",
            missing.to_string_lossy(),
            "at an unknown time",
        );
        click_and_update(&mut desktop, launcher, "Missing recent");
        let expected_missing = format!(
            "The project at {} is no longer available. It may have been moved or deleted.",
            missing.display()
        );
        let mut missing_surface = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(launcher),
        );
        assert!(missing_surface.find(expected_missing.as_str()).is_ok());
        std::fs::remove_dir(&existing).expect("remove temporary recent project directory");
    }

    #[test]
    fn rendered_final_save_failure_can_cancel_then_retry_to_successful_close() {
        let project = legacy_project(PathBuf::from("/tmp/native-flow-close.parchmint"), 42);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _boot) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });
        let native_window = desktop.project_windows[&project.window];
        *callbacks
            .close_results
            .lock()
            .expect("close results mutex poisoned") = vec![
            Ok(()),
            Err("disk unavailable again".to_owned()),
            Err("disk unavailable".to_owned()),
        ];
        let initial_close = desktop.update(Message::CloseRequested(native_window));
        complete_task(&mut desktop, initial_close);
        {
            let mut failed_surface = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(900.0, 620.0),
                desktop.view(native_window),
            );
            assert!(
                failed_surface
                    .find("Final save failed: disk unavailable")
                    .is_ok()
            );
            assert!(failed_surface.find("Retry").is_ok());
            assert!(failed_surface.find("Cancel Close").is_ok());
        }

        click_and_update(&mut desktop, native_window, "Cancel Close");
        {
            let mut cancelled_surface = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(900.0, 620.0),
                desktop.view(native_window),
            );
            assert!(
                cancelled_surface
                    .find("Final save failed: disk unavailable")
                    .is_err()
            );
        }

        let failed_again = desktop.update(Message::CloseRequested(native_window));
        complete_task(&mut desktop, failed_again);
        let mut retry_simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            desktop.view(native_window),
        );
        retry_simulator
            .click("Retry")
            .expect("rendered retry action");
        let retry_task = desktop.update(
            retry_simulator
                .into_messages()
                .next()
                .expect("retry message"),
        );
        assert!(desktop.closing_windows.contains(&native_window));
        complete_task(&mut desktop, retry_task);

        assert!(!desktop.windows.contains_key(&native_window));
        assert!(!desktop.project_windows.contains_key(&project.window));
        assert_eq!(
            callbacks
                .destroyed
                .lock()
                .expect("destroyed windows mutex poisoned")
                .as_slice(),
            [project.window]
        );
    }

    #[test]
    fn project_window_minimum_uses_the_shell_contract() {
        let settings = window_settings((1280.0, 720.0), ShellLayout::MIN_WINDOW_SIZE);

        assert_eq!(
            settings.min_size,
            Some(iced::Size::new(
                ShellLayout::MIN_WINDOW_SIZE.0 as f32,
                ShellLayout::MIN_WINDOW_SIZE.1 as f32,
            ))
        );
    }

    #[test]
    fn restored_tabs_route_through_session_authorized_lazy_open_effects() {
        let primary = "primary-unloaded".to_owned();
        let companion = "companion-unloaded".to_owned();

        assert_eq!(
            restored_document_effect(EditorPane::Primary, primary.clone()),
            ProjectEffect::OpenDocumentInPrimary(primary)
        );
        assert_eq!(
            restored_document_effect(EditorPane::Companion, companion.clone()),
            ProjectEffect::OpenDocumentInCompanion(companion)
        );
    }

    #[test]
    fn rapid_synopsis_edits_use_one_native_persistence_lane_and_ignore_reversed_completion() {
        let mut workspace = ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        let node_id = "chapter-one".to_owned();
        assert!(
            workspace
                .update(ProjectMessage::EditSynopsis {
                    node_id: node_id.clone(),
                    action: iced::widget::text_editor::Action::Move(
                        iced::widget::text_editor::Motion::End,
                    ),
                })
                .is_empty()
        );

        let first = workspace.update(ProjectMessage::EditSynopsis {
            node_id: node_id.clone(),
            action: iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Insert('a'),
            ),
        });
        let second = workspace.update(ProjectMessage::EditSynopsis {
            node_id,
            action: iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Insert('b'),
            ),
        });
        let commit = |effects: Vec<ProjectEffect>| match effects.as_slice() {
            [ProjectEffect::CommitSynopsis { node_id, synopsis }] => SynopsisCommit {
                node_id: node_id.clone(),
                synopsis: synopsis.clone(),
            },
            _ => panic!("every Synopsis keystroke emits one persistence intent"),
        };
        let first = commit(first);
        let second = commit(second);
        assert_ne!(first.synopsis, second.synopsis);

        let mut queue = SynopsisCommitQueue::default();
        assert_eq!(queue.enqueue(first.clone()), Some(first.clone()));
        assert_eq!(queue.enqueue(second.clone()), None);

        // The old Task::batch path could complete this newer request before
        // the older one. It was never started here, so that completion cannot
        // advance or corrupt the persistence lane.
        assert_eq!(queue.finish(&second, true), None);
        assert_eq!(queue.finish(&first, true), Some(second));
    }

    #[test]
    fn keyboard_accelerators_use_the_shared_catalog() {
        let bindings = parchmint_preferences::Keybindings::new();
        for (key, command) in [("n", "file.new"), ("v", "edit.paste"), ("b", "format.bold")] {
            assert_eq!(
                crate::shortcut_router::resolve(
                    &crate::shortcut_router::shortcut(
                        &keyboard::Key::Character(key.into()),
                        keyboard::Modifiers::COMMAND
                    ),
                    &bindings,
                    parchmint_preferences::ShortcutScope::Editor
                ),
                Some(command)
            );
        }
    }

    #[test]
    fn modified_document_preview_intents_extend_explorer_selection_without_opening_a_tab() {
        let mut command = ProjectMessage::PreviewHierarchyNode("chapter-two".to_owned());
        apply_hierarchy_pointer_modifiers(&mut command, keyboard::Modifiers::COMMAND);
        assert_eq!(
            command,
            ProjectMessage::SelectHierarchy {
                node_id: "chapter-two".to_owned(),
                gesture: SelectionGesture::Additive,
            }
        );

        let mut range = ProjectMessage::PreviewHierarchyNode("chapter-three".to_owned());
        apply_hierarchy_pointer_modifiers(&mut range, keyboard::Modifiers::SHIFT);
        assert_eq!(
            range,
            ProjectMessage::SelectHierarchy {
                node_id: "chapter-three".to_owned(),
                gesture: SelectionGesture::ContiguousRange,
            }
        );
    }

    #[test]
    fn late_mount_completion_cannot_replace_the_newly_active_tab() {
        let first = parchmint_domain::DocumentId::from_bytes([71; 16]);
        let second = parchmint_domain::DocumentId::from_bytes([72; 16]);
        let active = stable_id_string(second.as_bytes());

        assert!(!mount_matches_active_document(Some(&active), first));
        assert!(mount_matches_active_document(Some(&active), second));
        assert!(!mount_matches_active_document(None, second));
    }

    #[test]
    fn history_stale_hydration_uses_the_restored_document_revision() {
        let document = parchmint_domain::DocumentId::from_bytes([74; 16]);
        let snapshot = ProjectSnapshot {
            project: parchmint_domain::Project::new(parchmint_domain::ProjectId::from_bytes(
                [1; 16],
            )),
            document_summaries: Vec::new(),
            documents: vec![parchmint_application::DocumentSnapshot {
                document_id: document,
                body: "<p>restored writing</p>".into(),
                comments: Vec::new(),
                revision: 7.into(),
                visibility: parchmint_application::DocumentVisibility::Open,
            }],
            styles_css: String::new(),
        };
        let mut stale = CanonicalDocumentLoad::new(document, "<p>before restore</p>");
        stale.revision = 2.into();
        let restored = current_document_load(&snapshot, stale).unwrap();
        assert_eq!(restored.revision, EditorRevision::from(7));
        assert_eq!(restored.body, "<p>restored writing</p>");

        let mut newer = CanonicalDocumentLoad::new(document, "<p>newer writing</p>");
        newer.revision = 8.into();
        assert_eq!(
            current_document_load(&snapshot, newer.clone()).unwrap(),
            newer
        );
    }

    #[test]
    fn history_mutation_waits_for_pending_recovery_and_save() {
        for recovery in [false, true] {
            let project = legacy_project(PathBuf::from("/tmp/history-wait.parchmint"), 251);
            let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
                appearance: ResolvedAppearance::Light,
                appearance_mode: AppearanceMode::System,
                recent_projects: Vec::new(),
                projects: vec![project.clone()],
                locked_project: None,
                capture: None,
                callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
            });
            let window = desktop.project_windows[&project.window];
            let state = install_fixture_workspace(&mut desktop, window);
            let ticket = ProjectMutationTicket {
                effect: ProjectEffect::CreateNamedSnapshot("Milestone".into()),
                history_action: Some(HistoryWorkflowAction::NamedSnapshot),
                synopsis_commit: None,
            };
            state.project_mutations.enqueue(ticket.clone());
            state.autosave.save_in_flight = !recovery;
            state.autosave.recovery_projection_in_flight = recovery;
            let _waiting = NativeDesktop::launch_next_persistent_mutation(window, state);
            assert!(state.project_mutations.active.is_none());
            assert_eq!(state.project_mutations.queued.len(), 1);
            let completion = if recovery {
                Message::RecoveryProjectionPersisted {
                    window,
                    session: project.session,
                    result: Ok(ProjectionRun {
                        projected: BTreeMap::new(),
                        result: Ok(()),
                    }),
                }
            } else {
                Message::SaveFinished {
                    window,
                    session: project.session,
                    purpose: SavePurpose::Untracked,
                    result: Ok(0),
                }
            };
            let _resumed = desktop.update(completion);
            let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
                panic!("project")
            };
            assert_eq!(state.project_mutations.active, Some(ticket));
            assert!(state.project_mutations.queued.is_empty());
        }
    }

    #[test]
    fn unchanged_synopsis_completion_still_runs_the_newer_queued_edit() {
        let project = legacy_project(PathBuf::from("/tmp/unchanged-synopsis.parchmint"), 253);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let first = SynopsisCommit {
            node_id: "chapter".into(),
            synopsis: "Unchanged".into(),
        };
        let next = SynopsisCommit {
            node_id: "chapter".into(),
            synopsis: "Newer edit".into(),
        };
        assert_eq!(
            state.synopsis_commits.enqueue(first.clone()),
            Some(first.clone())
        );
        assert_eq!(state.synopsis_commits.enqueue(next.clone()), None);
        let ticket = ProjectMutationTicket {
            effect: ProjectEffect::CommitSynopsis {
                node_id: first.node_id.clone(),
                synopsis: first.synopsis.clone(),
            },
            history_action: None,
            synopsis_commit: Some(first),
        };
        state.project_mutations.active = Some(ticket.clone());
        // Hold the next command so we can inspect the queued durable edit.
        state.autosave.recovery_projection_in_flight = true;
        let notifications = state.notifications.len();
        let task = desktop.finish_project_effect(
            window,
            Some(ticket),
            None,
            Ok(ProjectEffectCompletion::Unchanged),
        );
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            unreachable!()
        };
        assert_eq!(state.synopsis_commits.in_flight.as_ref(), Some(&next));
        assert_eq!(
            state
                .project_mutations
                .queued
                .front()
                .unwrap()
                .synopsis_commit
                .as_ref(),
            Some(&next)
        );
        assert_eq!(state.notifications.len(), notifications);
        assert!(iced_test::runtime::task::into_stream(task).is_none());
    }

    #[test]
    fn history_workflow_acknowledges_only_captured_editor_revisions() {
        let project = legacy_project(PathBuf::from("/tmp/history-ack.parchmint"), 252);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let mutation = ProjectMutationTicket {
            effect: ProjectEffect::CreateNamedSnapshot("Milestone".into()),
            history_action: Some(HistoryWorkflowAction::NamedSnapshot),
            synopsis_commit: None,
        };
        state.project_mutations.active = Some(mutation.clone());
        state.autosave.save_in_flight = true;
        let later = SharedEditorSession::new(1);
        let saved_session = SharedEditorSession::new(2);
        state
            .autosave
            .mark_dirty(later.clone(), 3.into(), Instant::now());
        state
            .autosave
            .mark_dirty(saved_session.clone(), 4.into(), Instant::now());
        let captured =
            BTreeMap::from([(later.clone(), 2.into()), (saved_session.clone(), 4.into())]);
        let _completed = desktop.update(Message::HistoryWorkflowFinished {
            window,
            session: project.session,
            mutation,
            saved: AutosaveTicket {
                dirty_sessions: captured.clone(),
            },
            result: Ok(ProjectionRun {
                projected: captured,
                result: Ok(ProjectEffectCompletion::Unchanged),
            }),
        });
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert!(!state.autosave.save_in_flight);
        assert!(state.project_mutations.active.is_none());
        assert_eq!(
            state.autosave.dirty_sessions,
            BTreeMap::from([(later.clone(), 3.into())])
        );
        assert_eq!(
            state.autosave.projected_sessions.get(&later),
            Some(&EditorRevision::from(2))
        );
    }

    #[test]
    fn document_history_entry_uses_clicked_tab_and_ribbon_resets_project_scope() {
        let project = legacy_project(PathBuf::from("/tmp/history-entry.parchmint"), 254);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let workspace = state.workspace.as_mut().unwrap();
        workspace
            .editor_mut()
            .update(crate::EditorMessage::FocusPane(EditorPane::Companion));
        let panes = [EditorPane::Primary, EditorPane::Companion].map(|pane| {
            workspace
                .editor()
                .pane(pane)
                .active_document()
                .map(str::to_owned)
        });
        let _menu = desktop.update_project_surface(
            window,
            ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::OpenDocumentContext {
                pane: EditorPane::Primary,
                document_id: "chapter-one".into(),
                point: crate::Point::new(200.0, 80.0),
            }),
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        let workspace = state.workspace.as_ref().unwrap();
        assert_eq!(workspace.hierarchy_context_menu(), None);
        assert_eq!(
            workspace.tab_context().map(|(_, id, _)| id.as_str()),
            Some("chapter-one")
        );
        assert_eq!(workspace.editor().focused_pane(), EditorPane::Companion);
        assert_eq!(
            [EditorPane::Primary, EditorPane::Companion].map(|pane| {
                workspace
                    .editor()
                    .pane(pane)
                    .active_document()
                    .map(str::to_owned)
            }),
            panes
        );

        let _history = desktop.update_project_surface(
            window,
            ProjectSurfaceMessage::OpenDocumentHistory("chapter-one".into()),
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert_eq!(state.shell.destination(), RibbonDestination::History);
        let workspace = state.workspace.as_ref().unwrap();
        assert_eq!(
            workspace.history().active_document_filter(),
            Some("chapter-one")
        );
        assert_eq!(workspace.hierarchy_context_menu(), None);

        let _project = desktop.update_project_surface(
            window,
            ProjectSurfaceMessage::Navigate(RibbonDestination::History),
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert_eq!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .history()
                .active_document_filter(),
            None
        );
    }

    #[test]
    fn history_restoring_modal_blocks_navigation_shortcuts_and_authoring() {
        let project = legacy_project(PathBuf::from("/tmp/history-busy.parchmint"), 253);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        state.shell.select_destination(RibbonDestination::History);
        let workspace = state.workspace.as_mut().unwrap();
        workspace.update(ProjectMessage::RequestHistoryRestore {
            checkpoint_id: "checkpoint".into(),
        });
        workspace.update(ProjectMessage::ConfirmHistoryRestore);
        let view = workspace.editor().pane(EditorPane::Primary).view();
        assert!(state.history_restore_is_busy());
        assert!(
            NativeDesktop::apply_editor_command(state, view, crate::EditorCommand::ToggleBold)
                .unwrap()
                .is_none()
        );
        let _navigation = desktop.update_project_surface(
            window,
            ProjectSurfaceMessage::Navigate(RibbonDestination::Editor),
        );
        let _shortcut = desktop.activate_shortcut(window, "file.new");
        let _dismiss = desktop.update_project_surface(
            window,
            ProjectSurfaceMessage::Project(ProjectMessage::DismissModal),
        );
        assert!(desktop.project_chooser.is_none());
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert_eq!(state.shell.destination(), RibbonDestination::History);
        assert!(state.history_restore_is_busy());
        let _stale = desktop.finish_project_effect(
            window,
            Some(ProjectMutationTicket {
                effect: ProjectEffect::RestoreHistory {
                    checkpoint_id: "checkpoint".into(),
                    scope: crate::HistoryRestoreScope::EntireProject,
                },
                history_action: Some(HistoryWorkflowAction::Restore),
                synopsis_commit: None,
            }),
            None,
            Err(ProjectRuntimeError::StaleSession {
                session_id: 1,
                generation: 1,
            }),
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).unwrap() else {
            panic!("project")
        };
        assert!(!state.history_restore_is_busy());
        assert!(matches!(
            state.workspace.as_ref().unwrap().modal(),
            Some(crate::ProjectModal::Error { .. })
        ));
    }

    #[test]
    fn document_hydration_does_not_reconcile_over_live_outline_state() {
        let project = legacy_project(PathBuf::from("/tmp/hydration-race.parchmint"), 250);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let before = state
            .workspace
            .as_ref()
            .unwrap()
            .editor()
            .pane(EditorPane::Primary)
            .active_document()
            .map(str::to_owned);
        let rows = state.workspace.as_ref().unwrap().explorer().rows().len();
        let stale = ProjectSnapshot {
            project: parchmint_domain::Project::new(parchmint_domain::ProjectId::from_bytes(
                [1; 16],
            )),
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        NativeDesktop::accept_hydrated_snapshot(state, stale);
        assert_eq!(
            state.workspace.as_ref().unwrap().explorer().rows().len(),
            rows
        );
        assert_eq!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .editor()
                .pane(EditorPane::Primary)
                .active_document(),
            before.as_deref()
        );
    }

    #[test]
    fn runtime_event_only_marks_ignored_keyboard_input_as_accelerator_fallback() {
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyS),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: Some("s".into()),
            repeat: false,
        });
        let window = window::Id::unique();
        let Some(Message::RuntimeEvent {
            accelerator_fallback,
            ..
        }) = runtime_event(event.clone(), event::Status::Captured, window)
        else {
            panic!("captured keyboard event reaches the runtime router");
        };
        assert!(!accelerator_fallback);
        let Some(Message::RuntimeEvent {
            accelerator_fallback,
            ..
        }) = runtime_event(event, event::Status::Ignored, window)
        else {
            panic!("ignored keyboard event reaches the runtime router");
        };
        assert!(accelerator_fallback);
    }

    #[test]
    fn runtime_event_skips_text_input_but_keeps_global_keyboard_controls() {
        let window = window::Id::unique();
        let text_input = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("a".into()),
            modified_key: keyboard::Key::Character("a".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyA),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: Some("a".into()),
            repeat: false,
        });
        assert!(
            runtime_event(text_input, event::Status::Ignored, window).is_none(),
            "the focused widget already receives ordinary text input"
        );

        let navigation = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::ArrowUp),
            modified_key: keyboard::Key::Named(keyboard::key::Named::ArrowUp),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowUp),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: None,
            repeat: false,
        });
        assert!(
            runtime_event(navigation, event::Status::Ignored, window).is_some(),
            "Explorer navigation remains a window-wide fallback"
        );
        let local_find = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("f".into()),
            modified_key: keyboard::Key::Character("f".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyF),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: Some("f".into()),
            repeat: false,
        });
        assert!(
            runtime_event(local_find, event::Status::Ignored, window).is_none(),
            "the shared command router owns Find"
        );
        assert!(
            runtime_event(
                Event::Keyboard(keyboard::Event::ModifiersChanged(
                    keyboard::Modifiers::SHIFT
                )),
                event::Status::Ignored,
                window,
            )
            .is_some(),
            "pointer selection gestures observe modifier changes"
        );
    }

    #[test]
    fn resizing_ends_on_release_or_window_departure_before_drag_routing() {
        for event in [
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Event::Mouse(mouse::Event::CursorLeft),
            Event::Window(window::Event::Unfocused),
        ] {
            let project = legacy_project(PathBuf::from("/tmp/resize-release.parchmint"), 67);
            let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
                appearance: ResolvedAppearance::Light,
                appearance_mode: AppearanceMode::System,
                recent_projects: Vec::new(),
                projects: vec![project.clone()],
                locked_project: None,
                capture: None,
                callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
            });
            let id = desktop.project_windows[&project.window];
            for panel in [SidebarPanel::Explorer, SidebarPanel::Inspector] {
                let NativeWindow::Project(state) = desktop.windows.get_mut(&id).unwrap() else {
                    unreachable!()
                };
                state.resizing = Some(panel);
                let _ = desktop.runtime_event(id, event.clone(), false);
                let NativeWindow::Project(state) = desktop.windows.get(&id).unwrap() else {
                    unreachable!()
                };
                assert!(state.resizing.is_none(), "{event:?}");
            }
        }
    }

    #[test]
    fn window_wide_left_release_schedules_hierarchy_drag_completion() {
        let window = window::Id::unique();
        let Some(Message::RuntimeEvent { event, .. }) = runtime_event(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            event::Status::Ignored,
            window,
        ) else {
            panic!("left release reaches the native fallback router");
        };
        let project = legacy_project(PathBuf::from("/tmp/release-drag.parchmint"), 66);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let native_window = desktop.project_windows[&project.window];
        let task = desktop.runtime_event(native_window, event, true);
        let Some(stream) = iced_test::runtime::task::into_stream(task) else {
            panic!("release fallback schedules a completion message");
        };
        let actions = block_on(stream.collect::<Vec<_>>());
        assert!(actions.into_iter().any(|action| matches!(
            action,
            iced_test::runtime::Action::Output(
                Message::FinishHierarchyDrag { window }
            ) if window == native_window
        )));
    }

    #[test]
    fn shifted_file_close_uses_the_shared_command_dispatcher() {
        let project = legacy_project(PathBuf::from("/tmp/runtime-close.parchmint"), 65);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _boot) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let bindings = parchmint_preferences::Keybindings::new();
        let command = crate::shortcut_router::resolve(
            &crate::shortcut_router::shortcut(
                &keyboard::Key::Character("w".into()),
                keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            ),
            &bindings,
            parchmint_preferences::ShortcutScope::Editor,
        )
        .unwrap();
        let message = Message::Shortcut { window, command };
        let _close = desktop.update(message);

        assert!(desktop.closing_windows.contains(&window));
    }

    #[test]
    fn spellcheck_waits_for_a_completed_word_boundary() {
        use parchmint_editor_iced::{MountedEditorKeyCommand, MountedEditorMessage};

        assert!(!completes_spellcheck_word(
            &MountedEditorMessage::InsertText("unfinished".to_owned(),)
        ));
        assert!(completes_spellcheck_word(
            &MountedEditorMessage::InsertText("finished ".to_owned(),)
        ));
        assert!(completes_spellcheck_word(
            &MountedEditorMessage::InsertText("finished,".to_owned(),)
        ));
        assert!(completes_spellcheck_word(
            &MountedEditorMessage::KeyCommand(MountedEditorKeyCommand::SplitBlock,)
        ));
        assert!(!completes_spellcheck_word(
            &MountedEditorMessage::KeyCommand(MountedEditorKeyCommand::Backspace,)
        ));
    }

    #[test]
    fn blocking_callback_helper_leaves_the_event_loop_thread() {
        let event_loop_thread = std::thread::current().id();
        let worker_thread = block_on(NativeDesktop::run_blocking_operation(
            "test callback",
            || Ok(std::thread::current().id()),
        ))
        .expect("blocking callback worker");

        assert_ne!(worker_thread, event_loop_thread);
    }

    #[test]
    fn worker_launch_helper_delivers_the_completed_result() {
        let (sender, receiver) = iced::futures::channel::oneshot::channel();
        NativeDesktop::launch_worker(
            "test worker",
            || 42_u8,
            move |result| sender.send(result).is_ok(),
        )
        .expect("worker launches");

        assert_eq!(block_on(receiver), Ok(42));
    }

    #[test]
    fn worker_launch_helper_finishes_after_a_dropped_delivery() {
        let (sender, receiver) = iced::futures::channel::oneshot::channel::<u8>();
        drop(receiver);
        let (completed_sender, completed_receiver) = iced::futures::channel::oneshot::channel();
        let completed = Arc::new(AtomicBool::new(false));
        let completed_in_worker = Arc::clone(&completed);
        NativeDesktop::launch_worker(
            "dropped test worker",
            || 42_u8,
            move |result| {
                let delivered = sender.send(result).is_ok();
                completed_in_worker.store(true, Ordering::Relaxed);
                let _ = completed_sender.send(());
                delivered
            },
        )
        .expect("worker launches");

        assert_eq!(block_on(completed_receiver), Ok(()));
        assert!(completed.load(Ordering::Relaxed));
    }

    #[test]
    fn worker_launch_failure_message_names_the_operation() {
        let error = std::io::Error::other("resource unavailable");

        assert_eq!(
            worker_launch_failure("export project", &error),
            "could not start export project worker: resource unavailable"
        );
    }

    #[test]
    fn remounting_a_detached_tab_reuses_its_live_editor_session() {
        let adapter = EditorIcedAdapter::new(parchmint_editor_iced::EditorIcedConfig::default())
            .expect("editor adapter");
        let document = parchmint_editor_api::DocumentId::from_bytes([61; 16]);
        let first_view = ViewId::from_bytes([62; 16]);
        let viewport = EditorViewport::new(320.0, 240.0).expect("editor viewport");
        let first = MountedEditorBinding::mount(
            &adapter,
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(document, "draft")),
                WindowCapability::new(61, 1),
                first_view,
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("first tab mount");
        let session = first.session();
        adapter
            .input_en_us(session.clone(), first_view, " retained")
            .expect("mounted edit");
        first.detach().expect("tab switch detaches its view");

        let retained = BTreeMap::from([(document, session.clone())]);
        let remounted = MountedEditorBinding::mount(
            &adapter,
            MountedEditorBindingConfig::new(
                mount_session_for_document(
                    None,
                    &retained,
                    document,
                    CanonicalDocumentLoad::new(document, "stale persisted snapshot"),
                ),
                WindowCapability::new(61, 1),
                ViewId::from_bytes([63; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("returning tab remounts retained session");

        assert_eq!(
            adapter
                .primary_visible_block(session)
                .expect("live retained text")
                .text(),
            " retaineddraft"
        );
        remounted.detach().expect("remounted tab detaches");
    }

    #[test]
    fn formatting_is_applied_before_a_later_selection_or_document_switch() {
        let project = legacy_project(PathBuf::from("/tmp/editor-dispatch.parchmint"), 161);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let (adapter, binding, request) = clipboard_fixture(
            "<p>Manuscript words</p>",
            EditorSelection::new(0.into(), 10.into()),
            MountedEditorClipboardIntent::Copy,
        );
        state.project.editor = Some(adapter.clone());
        state.editor_bindings.insert(EditorPane::Primary, binding);

        let _pending = NativeDesktop::editor_effect_tasks(
            window,
            state,
            vec![EditorEffect::Command {
                view: request.view,
                command: crate::EditorCommand::ToggleBold,
            }],
        );

        // Native events may change selection or mount a Research note before
        // any returned task runs. The authoring action must already be done.
        let revision = adapter.revision(request.editor_session.clone()).unwrap();
        let projection =
            block_on(adapter.project(request.editor_session.clone(), revision)).unwrap();
        assert_eq!(
            projection.body(),
            "<p><strong>Manuscript</strong> words</p>"
        );
        assert_eq!(
            state.autosave.dirty_sessions.get(&request.editor_session),
            Some(&revision)
        );

        adapter
            .cache_visible_blocks(request.editor_session.clone(), request.view, [])
            .unwrap();
        let result = NativeDesktop::apply_editor_command(
            state,
            request.view,
            crate::EditorCommand::ToggleItalic,
        );
        assert!(
            result.is_err(),
            "missing layout must report a presentation failure"
        );
        let accepted = adapter.revision(request.editor_session.clone()).unwrap();
        assert!(
            accepted > revision,
            "the document transaction completed before rendering failed"
        );
        assert_eq!(
            state.autosave.dirty_sessions.get(&request.editor_session),
            Some(&accepted)
        );
        assert!(
            block_on(adapter.project(request.editor_session, accepted))
                .unwrap()
                .body()
                .contains("<em>")
        );
    }

    #[test]
    fn queued_canvas_input_cannot_follow_a_reused_pane_into_another_document() {
        let project = legacy_project(PathBuf::from("/tmp/stale-editor-input.parchmint"), 162);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let state = install_fixture_workspace(&mut desktop, window);
        let editor = state.workspace.as_mut().unwrap().editor_mut();
        let view = editor.pane(EditorPane::Primary).view();
        let mount_generation = editor.pane(EditorPane::Primary).mount_generation();
        editor.update(crate::EditorMessage::OpenTab {
            pane: EditorPane::Primary,
            tab: crate::TabSpec::new("new-chapter", "New chapter"),
        });
        editor.update(crate::EditorMessage::FocusPane(EditorPane::Companion));
        let adapter = Arc::new(EditorIcedAdapter::new(Default::default()).unwrap());
        let binding = MountedEditorBinding::mount(
            adapter.as_ref(),
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(
                    parchmint_domain::DocumentId::from_bytes([163; 16]),
                    "<p>New chapter</p>",
                )),
                project.window,
                view,
                EditorViewport::new(400.0, 300.0).unwrap(),
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .unwrap();
        let session = binding.session();
        state.project.editor = Some(adapter.clone());
        state.editor_bindings.insert(EditorPane::Primary, binding);

        let _task = desktop.update(Message::ProjectSurface {
            window,
            message: ProjectSurfaceMessage::EditorCenter(EditorCenterMessage::Mounted {
                pane: EditorPane::Primary,
                view,
                mount_generation,
                message: parchmint_editor_iced::MountedEditorMessage::InsertText(
                    "WRONG DOCUMENT".into(),
                ),
            }),
        });
        assert_eq!(
            adapter.revision(session.clone()).unwrap(),
            EditorRevision::default()
        );
        assert_eq!(
            block_on(adapter.project(session.clone(), EditorRevision::default()))
                .unwrap()
                .body(),
            "<p>New chapter</p>"
        );
        let NativeWindow::Project(state) = &desktop.windows[&window] else {
            panic!("project")
        };
        assert_eq!(
            state.workspace.as_ref().unwrap().editor().focused_pane(),
            EditorPane::Companion
        );
        assert!(state.autosave.dirty_sessions.is_empty());
        let focus_before = adapter
            .view_snapshot(session.clone(), view)
            .unwrap()
            .presentation
            .focused;
        let _late_completion = desktop.update(Message::EditorEffectFinished {
            window,
            mutation: None,
            target: Some((EditorPane::Primary, mount_generation)),
            draft_mount: None,
            result: Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::RestoreFocus { view },
            )),
        });
        assert_eq!(
            adapter
                .view_snapshot(session, view)
                .unwrap()
                .presentation
                .focused,
            focus_before
        );
    }

    #[test]
    fn persistence_deadlines_sleep_until_needed_and_rearm_for_new_edits() {
        let start = Instant::now();
        let session = SharedEditorSession::new(1);
        let mut autosave = AutosaveState::default();
        assert_eq!(autosave.next_deadline(), None);
        autosave.mark_dirty(session.clone(), 1.into(), start);
        assert_eq!(autosave.next_deadline(), Some(start));
        autosave.recovery_projection_in_flight = true;
        assert_eq!(autosave.next_deadline(), None);
        autosave.recovery_projection_in_flight = false;
        autosave.last_recovery_projection = Some(start);
        autosave.record_projected([(session.clone(), 1.into())]);
        assert!(!autosave.should_capture_recovery(start + Duration::from_secs(10)));
        assert_eq!(
            autosave.next_deadline(),
            Some(start + AutosaveState::IDLE_DELAY)
        );
        autosave.mark_dirty(session.clone(), 2.into(), start + Duration::from_secs(1));
        assert_eq!(
            autosave.next_deadline(),
            Some(start + AutosaveState::RECOVERY_PROJECTION_INTERVAL)
        );
        autosave.save_in_flight = true;
        assert_eq!(autosave.next_deadline(), None);
        autosave.finish_save(&AutosaveTicket {
            dirty_sessions: BTreeMap::from([(session, 2.into())]),
        });
        assert_eq!(autosave.next_deadline(), None);
    }

    #[test]
    fn autosave_waits_a_minute_for_idle_and_caps_continuous_input() {
        let start = Instant::now();
        let mut autosave = AutosaveState::default();
        let session = SharedEditorSession::new(1);
        autosave.mark_dirty(session.clone(), 1.into(), start);

        assert!(!autosave.should_save(start + Duration::from_secs(59)));
        assert!(autosave.should_save(start + Duration::from_secs(60)));

        autosave.save_in_flight = true;
        autosave.finish_save(&AutosaveTicket {
            dirty_sessions: BTreeMap::from([(session.clone(), 1.into())]),
        });
        assert!(!autosave.should_save(start + Duration::from_secs(3_600)));

        autosave.mark_dirty(session, 2.into(), start + Duration::from_secs(299));
        assert!(!autosave.should_save(start + Duration::from_secs(358)));
        assert!(autosave.should_save(start + Duration::from_secs(359)));
    }

    #[test]
    fn failed_autosave_backs_off_without_discarding_dirty_edits() {
        let now = Instant::now();
        let mut autosave = AutosaveState::default();
        autosave.mark_dirty(
            SharedEditorSession::new(1),
            1.into(),
            now - AutosaveState::IDLE_DELAY,
        );
        autosave.explicit_save_waiting = true;
        autosave.failed();
        let retry = autosave.retry_after.expect("retry deadline");
        assert!(!autosave.should_save(now));
        assert!(!autosave.should_capture_recovery(now));
        assert!(!autosave.explicit_save_waiting);
        assert_eq!(autosave.next_deadline(), Some(retry));
        assert!(autosave.should_save(retry));
        assert!(autosave.should_capture_recovery(retry));
    }

    #[test]
    fn recovery_projection_is_bounded_and_does_not_wait_for_idle_autosave() {
        let start = Instant::now();
        let mut autosave = AutosaveState::default();
        autosave.mark_dirty(SharedEditorSession::new(1), 1.into(), start);

        assert!(autosave.should_capture_recovery(start));
        autosave.recovery_projection_in_flight = true;
        assert!(
            !autosave.should_capture_recovery(start + AutosaveState::RECOVERY_PROJECTION_INTERVAL),
            "only one recovery projection may run at a time"
        );
        autosave.recovery_projection_in_flight = false;
        autosave.last_recovery_projection = Some(start);
        assert!(!autosave.should_capture_recovery(
            start + AutosaveState::RECOVERY_PROJECTION_INTERVAL - Duration::from_millis(1)
        ));
        assert!(
            autosave.should_capture_recovery(start + AutosaveState::RECOVERY_PROJECTION_INTERVAL)
        );
        assert!(
            !autosave.should_save(start + AutosaveState::RECOVERY_PROJECTION_INTERVAL),
            "recovery capture must protect recent input before ordinary autosave is due"
        );
    }

    #[test]
    fn autosave_plans_an_unfocused_retained_dirty_session() {
        let adapter = EditorIcedAdapter::new(parchmint_editor_iced::EditorIcedConfig::default())
            .expect("editor adapter");
        let viewport = EditorViewport::new(320.0, 240.0).expect("editor viewport");
        let retained_binding = MountedEditorBinding::mount(
            &adapter,
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(
                    parchmint_editor_api::DocumentId::from_bytes([81; 16]),
                    "retained",
                )),
                WindowCapability::new(81, 1),
                ViewId::from_bytes([82; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("retained editor mount");
        let retained_session = retained_binding.session();
        adapter
            .input_en_us(retained_session.clone(), retained_binding.view(), "dirty ")
            .expect("retained edit");
        retained_binding.detach().expect("retained view detaches");
        let focused_binding = MountedEditorBinding::mount(
            &adapter,
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(
                    parchmint_editor_api::DocumentId::from_bytes([83; 16]),
                    "focused",
                )),
                WindowCapability::new(81, 1),
                ViewId::from_bytes([84; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("focused editor mount");
        let focused_session = focused_binding.session();
        let sessions =
            deduplicated_editor_sessions([focused_session.clone()], [retained_session.clone()]);
        let projected = BTreeMap::from([
            (retained_session.clone(), EditorRevision::default()),
            (focused_session.clone(), EditorRevision::default()),
        ]);

        let plans = editor_projection_plans(&adapter, sessions, &projected)
            .expect("autosave projection plans");

        assert_eq!(
            plans,
            vec![EditorProjectionPlan {
                session: retained_session,
                revision: 1.into(),
            }]
        );
    }

    #[test]
    fn final_close_continuation_runs_only_after_every_projection() {
        let first = SharedEditorSession::new(91);
        let second = SharedEditorSession::new(92);
        let plans = vec![
            EditorProjectionPlan {
                session: first,
                revision: 3.into(),
            },
            EditorProjectionPlan {
                session: second,
                revision: 7.into(),
            },
        ];
        let events = RefCell::new(Vec::new());

        let run: ProjectionRun<(), String> = run_projection_sequence(
            &plans,
            |plan| {
                events
                    .borrow_mut()
                    .push(format!("project-{}", plan.revision.value()));
                Ok(())
            },
            || {
                events.borrow_mut().push("close".to_owned());
                Ok(())
            },
        );

        assert!(run.result.is_ok());
        assert_eq!(events.into_inner(), ["project-3", "project-7", "close"]);
    }

    #[test]
    fn projection_failure_blocks_close_and_retry_keeps_completed_frontier() {
        let first = SharedEditorSession::new(101);
        let second = SharedEditorSession::new(102);
        let plans = vec![
            EditorProjectionPlan {
                session: first.clone(),
                revision: 4.into(),
            },
            EditorProjectionPlan {
                session: second.clone(),
                revision: 6.into(),
            },
        ];
        let close_calls = RefCell::new(0_u8);
        let failed = run_projection_sequence(
            &plans,
            |plan| {
                if plan.session == second {
                    Err("injected projection failure".to_owned())
                } else {
                    Ok(())
                }
            },
            || {
                *close_calls.borrow_mut() += 1;
                Ok(())
            },
        );
        assert_eq!(failed.result, Err("injected projection failure".to_owned()));
        assert_eq!(*close_calls.borrow(), 0);
        assert_eq!(
            failed.projected,
            BTreeMap::from([(first.clone(), 4.into())])
        );

        let retry = plans
            .iter()
            .filter(|plan| failed.projected.get(&plan.session) < Some(&plan.revision))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(retry, vec![plans[1].clone()]);
        let succeeded: ProjectionRun<(), String> = run_projection_sequence(
            &retry,
            |_| Ok(()),
            || {
                *close_calls.borrow_mut() += 1;
                Ok(())
            },
        );
        assert!(succeeded.result.is_ok());
        assert_eq!(*close_calls.borrow(), 1);
        assert_eq!(failed.projected.get(&first), Some(&4.into()));
    }

    #[test]
    fn one_shared_session_mounted_twice_is_projected_once() {
        let adapter = EditorIcedAdapter::new(parchmint_editor_iced::EditorIcedConfig::default())
            .expect("editor adapter");
        let viewport = EditorViewport::new(320.0, 240.0).expect("editor viewport");
        let first = MountedEditorBinding::mount(
            &adapter,
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(
                    parchmint_editor_api::DocumentId::from_bytes([111; 16]),
                    "shared",
                )),
                WindowCapability::new(111, 1),
                ViewId::from_bytes([112; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("first shared mount");
        let session = first.session();
        let second = MountedEditorBinding::mount(
            &adapter,
            MountedEditorBindingConfig::new(
                MountedEditorSession::Reuse(session.clone()),
                WindowCapability::new(111, 1),
                ViewId::from_bytes([113; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("second shared mount");
        adapter
            .input_en_us(session.clone(), first.view(), "dirty ")
            .expect("shared edit");
        let sessions =
            deduplicated_editor_sessions([first.session(), second.session()], std::iter::empty());

        let plans = editor_projection_plans(
            &adapter,
            sessions,
            &BTreeMap::from([(session.clone(), EditorRevision::default())]),
        )
        .expect("shared projection plan");

        assert_eq!(
            plans,
            vec![EditorProjectionPlan {
                session,
                revision: 1.into(),
            }]
        );
    }

    fn synopsis_ticket(node: &str, synopsis: &str) -> ProjectMutationTicket {
        let commit = SynopsisCommit {
            node_id: node.to_owned(),
            synopsis: synopsis.to_owned(),
        };
        ProjectMutationTicket {
            effect: ProjectEffect::CommitSynopsis {
                node_id: commit.node_id.clone(),
                synopsis: commit.synopsis.clone(),
            },
            history_action: None,
            synopsis_commit: Some(commit),
        }
    }

    #[test]
    fn project_mutation_barrier_serializes_saves_and_blocks_close_through_retry() {
        let first = synopsis_ticket("chapter", "first");
        let second = synopsis_ticket("chapter", "second");
        let mut mutations = ProjectMutationState::default();

        assert_eq!(mutations.enqueue(first.clone()), None);
        assert_eq!(mutations.start_next(), Some(first.clone()));
        assert_eq!(mutations.enqueue(second.clone()), None);
        assert!(mutations.blocks_close());
        assert_eq!(mutations.succeed(&first), None);
        assert_eq!(mutations.start_next(), Some(second.clone()));
        assert!(mutations.blocks_close(), "save one cannot clear save two");

        mutations.fail_effect(second.clone());
        assert!(
            mutations.blocks_close(),
            "failure remains a durability barrier"
        );
        assert_eq!(mutations.retry_failed_effect(), Some(second.clone()));
        assert!(mutations.blocks_close());
        assert_eq!(mutations.succeed(&second), None);
        assert!(!mutations.blocks_close());
    }

    #[test]
    fn rapid_structural_effects_launch_only_after_the_prior_effect_is_durable() {
        let rename = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "chapter".to_owned(),
                title: "Renamed".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let settings = ProjectMutationTicket {
            effect: ProjectEffect::SetProjectExportSettings(
                parchmint_domain::ProjectExportSettings::default(),
            ),
            history_action: None,
            synopsis_commit: None,
        };
        let mut mutations = ProjectMutationState::default();

        assert_eq!(mutations.enqueue(rename.clone()), None);
        assert_eq!(mutations.start_next(), Some(rename.clone()));
        assert_eq!(mutations.enqueue(settings.clone()), None);
        assert_eq!(mutations.active, Some(rename.clone()));
        assert_eq!(mutations.succeed(&rename), None);
        assert_eq!(mutations.start_next(), Some(settings.clone()));
        assert_eq!(mutations.active, Some(settings.clone()));
        assert_eq!(mutations.succeed(&settings), None);
        assert!(!mutations.blocks_close());
    }

    #[test]
    fn inspector_typing_coalesces_to_one_durable_effect_after_a_pause() {
        let now = Instant::now();
        let mut queue = DeferredInspectorCommitQueue::default();
        queue.schedule(
            ProjectEffect::CommitNodeTitle {
                node_id: "chapter-one".to_owned(),
                title: "Ch".to_owned(),
            },
            now,
        );
        queue.schedule(
            ProjectEffect::CommitNodeTitle {
                node_id: "chapter-one".to_owned(),
                title: "Chapter One".to_owned(),
            },
            now + Duration::from_millis(300),
        );
        queue.schedule(
            ProjectEffect::CommitMetadataValue {
                node_id: "chapter-one".to_owned(),
                field_id: "status".to_owned(),
                value: "Draft".to_owned(),
            },
            now,
        );

        assert_eq!(
            queue.take_due(now + INSPECTOR_COMMIT_DELAY),
            [ProjectEffect::CommitMetadataValue {
                node_id: "chapter-one".to_owned(),
                field_id: "status".to_owned(),
                value: "Draft".to_owned(),
            }]
        );
        assert_eq!(
            queue.take_due(now + Duration::from_millis(1_100)),
            [ProjectEffect::CommitNodeTitle {
                node_id: "chapter-one".to_owned(),
                title: "Chapter One".to_owned(),
            }]
        );
    }

    #[test]
    fn applied_non_idempotent_effect_retries_only_its_failed_save() {
        let create = ProjectMutationTicket {
            effect: ProjectEffect::CreateHierarchy {
                parent_id: "manuscript".to_owned(),
                kind: crate::HierarchyItemKind::Document,
                title: "Untitled".into(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let mut mutations = ProjectMutationState::default();
        let mut effect_executions = 0;

        mutations.enqueue(create.clone());
        let launched = mutations.start_next().expect("effect launches once");
        effect_executions += 1;
        mutations.fail_save(launched);

        assert_eq!(mutations.retry_failed_save(), Some(create.clone()));
        assert_eq!(effect_executions, 1, "save retry must not replay create");
        assert_eq!(mutations.succeed(&create), None);
        assert!(!mutations.blocks_close());
    }

    #[test]
    fn opaque_replacement_and_project_dictionary_mutations_block_close_through_save() {
        let mut mutations = OpaqueMutationState::default();
        let replacement = mutations.begin(OpaqueMutationKind::Replacement);
        let dictionary = mutations.begin(OpaqueMutationKind::ProjectDictionary);
        mutations.enqueue(replacement, 0, |_| Task::none());
        mutations.enqueue(dictionary, 0, |_| Task::none());
        let first = mutations.queued.pop_front().expect("replacement queued");
        mutations.active = Some(first);
        assert!(mutations.blocks_close());

        mutations.finish(replacement);
        let second = mutations.queued.pop_front().expect("dictionary queued");
        mutations.active = Some(second);
        assert!(
            mutations.blocks_close(),
            "dictionary save is still outstanding"
        );
        mutations.fail_save(dictionary);
        assert!(
            mutations.blocks_close(),
            "failed save remains a close barrier"
        );
        assert_eq!(mutations.failed_save.take(), Some(dictionary));
        mutations.active = Some(PendingOpaqueMutation {
            token: dictionary,
            prior_projects: 0,
            launch: Arc::new(|_| Task::none()),
        });
        mutations.fail_save(dictionary);
        assert_eq!(mutations.failed_save, Some(dictionary));
        assert!(mutations.active.is_none());
        mutations.finish(dictionary);
        assert!(!mutations.blocks_close());

        assert!(editor_effect_requires_durability(
            &EditorEffect::SpellingDictionaryAction {
                view: ViewId::from_bytes([131; 16]),
                word: "parchmint".to_owned(),
                scope: crate::SpellingDictionaryScope::Project,
                add: true,
            }
        ));
    }

    #[test]
    fn first_mutation_completion_preserves_the_next_optimistic_edit() {
        let first = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "chapter-one".to_owned(),
                title: "First rename".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let second = ProjectMutationTicket {
            effect: ProjectEffect::CommitMetadataValue {
                node_id: "chapter-two".to_owned(),
                field_id: "status".to_owned(),
                value: "Revised locally".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let mut mutations = ProjectMutationState::default();
        assert_eq!(mutations.enqueue(first.clone()), None);
        assert_eq!(mutations.start_next(), Some(first.clone()));
        assert_eq!(mutations.enqueue(second.clone()), None);

        assert!(!should_reconcile_refreshed_presentation(
            Some(&first),
            None,
            true
        ));
        assert_eq!(mutations.succeed(&first), None);
        assert_eq!(mutations.start_next(), Some(second.clone()));
        assert_eq!(mutations.active, Some(second));
    }

    #[test]
    fn queued_explicit_save_intent_survives_an_active_save_failure() {
        let mut autosave = AutosaveState {
            save_in_flight: true,
            explicit_save_waiting: true,
            ..Default::default()
        };

        autosave.save_in_flight = false;

        assert!(
            autosave.explicit_save_waiting,
            "failure must leave the queued explicit request retryable"
        );
    }

    #[test]
    fn clean_explicit_save_does_not_request_an_empty_persistence_write() {
        let now = Instant::now();
        let session = SharedEditorSession::new(123);
        let mut autosave = AutosaveState::default();

        assert!(!autosave.requires_projection_save(false));
        assert!(autosave.requires_projection_save(true));

        autosave.mark_dirty(session, EditorRevision::from(1), now);
        assert!(autosave.requires_projection_save(false));
    }

    #[test]
    fn persistent_scheduler_orders_project_replacement_dictionary_and_later_project_work() {
        let rename = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "chapter".to_owned(),
                title: "Renamed".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let metadata = ProjectMutationTicket {
            effect: ProjectEffect::CommitMetadataValue {
                node_id: "chapter".to_owned(),
                field_id: "status".to_owned(),
                value: "Done".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let mut projects = ProjectMutationState::default();
        let mut opaque = OpaqueMutationState::default();
        projects.enqueue(rename.clone());
        let replacement = opaque.begin(OpaqueMutationKind::Replacement);
        opaque.enqueue(replacement, projects.queued.len(), |_| Task::none());
        let dictionary = opaque.begin(OpaqueMutationKind::ProjectDictionary);
        opaque.enqueue(dictionary, projects.queued.len(), |_| Task::none());
        projects.enqueue(metadata.clone());

        assert_eq!(
            next_persistent_mutation_lane(&projects, &opaque),
            Some(PersistentMutationLane::Project)
        );
        assert_eq!(projects.start_next(), Some(rename.clone()));
        for pending in &mut opaque.queued {
            pending.prior_projects -= 1;
        }
        projects.succeed(&rename);
        assert_eq!(
            next_persistent_mutation_lane(&projects, &opaque),
            Some(PersistentMutationLane::Opaque(
                OpaqueMutationKind::Replacement
            ))
        );
        let first = opaque.queued.pop_front().expect("replacement queued");
        opaque.active = Some(first);
        assert!(next_persistent_mutation_lane(&projects, &opaque).is_none());
        opaque.finish(replacement);
        assert_eq!(
            next_persistent_mutation_lane(&projects, &opaque),
            Some(PersistentMutationLane::Opaque(
                OpaqueMutationKind::ProjectDictionary
            ))
        );
        let second = opaque.queued.pop_front().expect("dictionary queued");
        opaque.active = Some(second);
        opaque.finish(dictionary);
        assert_eq!(
            next_persistent_mutation_lane(&projects, &opaque),
            Some(PersistentMutationLane::Project)
        );
        assert_eq!(projects.start_next(), Some(metadata));
        assert!(projects.blocks_close());
    }

    #[test]
    fn recovery_and_history_workflows_are_typed_persistent_close_barriers() {
        let mut mutations = OpaqueMutationState::default();
        for kind in [
            OpaqueMutationKind::RecoveryAccept,
            OpaqueMutationKind::RecoveryDiscard,
            OpaqueMutationKind::HistoryReinitialize,
        ] {
            let token = mutations.begin(kind);
            mutations.enqueue(token, 0, |_| Task::none());
        }
        assert!(mutations.blocks_close());
        assert_eq!(
            next_persistent_mutation_lane(&ProjectMutationState::default(), &mutations),
            Some(PersistentMutationLane::Opaque(
                OpaqueMutationKind::RecoveryAccept
            ))
        );
    }

    #[test]
    fn first_persistent_failure_stops_queue_until_exact_retry_succeeds() {
        let project = legacy_project(PathBuf::from("/tmp/failure-lane.parchmint"), 141);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let first = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "one".to_owned(),
                title: "First".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let second = ProjectMutationTicket {
            effect: ProjectEffect::CommitNodeTitle {
                node_id: "two".to_owned(),
                title: "Second".to_owned(),
            },
            history_action: None,
            synopsis_commit: None,
        };
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        state.project_mutations.active = Some(first.clone());
        state.project_mutations.queued.push_back(second.clone());
        state.autosave.close_after_save = true;

        let _failed = desktop.after_persistent_mutation_terminal(
            window,
            PersistentMutationTerminal::ProjectEffectFailed(first.clone()),
            Some("injected failure".to_owned()),
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert_eq!(state.project_mutations.failed_effect, Some(first.clone()));
        assert_eq!(state.project_mutations.queued.front(), Some(&second));
        assert!(state.project_mutations.active.is_none());
        assert!(desktop.close_failures.contains_key(&project.window));

        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window")
        };
        assert_eq!(
            state.project_mutations.retry_failed_effect(),
            Some(first.clone())
        );
        let _succeeded = desktop.after_persistent_mutation_terminal(
            window,
            PersistentMutationTerminal::ProjectSucceeded(first),
            None,
        );
        let NativeWindow::Project(state) = desktop.windows.get(&window).expect("project") else {
            panic!("project window")
        };
        assert_eq!(state.project_mutations.active, Some(second));
    }

    #[test]
    fn explicit_save_projects_every_dirty_session_before_becoming_clean() {
        let first = SharedEditorSession::new(121);
        let second = SharedEditorSession::new(122);
        let plans = vec![
            EditorProjectionPlan {
                session: first.clone(),
                revision: 2.into(),
            },
            EditorProjectionPlan {
                session: second.clone(),
                revision: 5.into(),
            },
        ];
        let events = RefCell::new(Vec::new());
        let run: ProjectionRun<u64, String> = run_projection_sequence(
            &plans,
            |plan| {
                events
                    .borrow_mut()
                    .push(format!("project-{}", plan.revision.value()));
                Ok(())
            },
            || {
                events.borrow_mut().push("explicit-save".to_owned());
                Ok(9_u64)
            },
        );
        let mut autosave = AutosaveState::default();
        autosave.mark_dirty(first.clone(), 2.into(), Instant::now());
        autosave.mark_dirty(second.clone(), 5.into(), Instant::now());
        let ticket = AutosaveTicket {
            dirty_sessions: autosave.dirty_sessions.clone(),
        };
        autosave.record_projected(run.projected);
        assert!(!autosave.is_clean());
        assert_eq!(run.result, Ok(9));
        autosave.finish_save(&ticket);

        assert_eq!(
            events.into_inner(),
            ["project-2", "project-5", "explicit-save"]
        );
        assert!(autosave.is_clean());
    }

    #[test]
    fn failed_synopsis_keeps_the_latest_visible_draft_for_retry() {
        let first = SynopsisCommit {
            node_id: "chapter".to_owned(),
            synopsis: "first".to_owned(),
        };
        let latest = SynopsisCommit {
            node_id: "chapter".to_owned(),
            synopsis: "latest local draft".to_owned(),
        };
        let mut queue = SynopsisCommitQueue::default();
        assert_eq!(queue.enqueue(first.clone()), Some(first.clone()));
        assert_eq!(queue.enqueue(latest.clone()), None);
        assert_eq!(queue.finish(&first, false), None);

        assert_eq!(queue.retain_latest_failed(&first), latest);
    }

    #[test]
    fn successful_project_teardown_closes_unique_mounted_and_retained_sessions() {
        let project = legacy_project(PathBuf::from("/tmp/session-teardown.parchmint"), 123);
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let window = desktop.project_windows[&project.window];
        let adapter = Arc::new(
            EditorIcedAdapter::new(parchmint_editor_iced::EditorIcedConfig::default())
                .expect("editor adapter"),
        );
        let viewport = EditorViewport::new(320.0, 240.0).expect("editor viewport");
        let mounted_document = parchmint_domain::DocumentId::from_bytes([123; 16]);
        let retained_document = parchmint_domain::DocumentId::from_bytes([124; 16]);
        let first = MountedEditorBinding::mount(
            adapter.as_ref(),
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(mounted_document, "one")),
                project.window,
                ViewId::from_bytes([125; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("first mount");
        let mounted_session = first.session();
        let second = MountedEditorBinding::mount(
            adapter.as_ref(),
            MountedEditorBindingConfig::new(
                MountedEditorSession::Reuse(mounted_session.clone()),
                project.window,
                ViewId::from_bytes([126; 16]),
                viewport,
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("shared second mount");
        let retained = block_on(adapter.open(CanonicalDocumentLoad::new(retained_document, "two")));
        let NativeWindow::Project(state) = desktop.windows.get_mut(&window).expect("project")
        else {
            panic!("project window");
        };
        state.project.editor = Some(adapter.clone());
        state.editor_bindings.insert(EditorPane::Primary, first);
        state.editor_bindings.insert(EditorPane::Companion, second);
        state
            .mounted_documents
            .insert(EditorPane::Primary, mounted_document);
        state
            .mounted_documents
            .insert(EditorPane::Companion, mounted_document);
        state
            .retained_editor_sessions
            .insert(retained_document, retained.clone());

        NativeDesktop::teardown_editor_sessions(state);

        assert!(adapter.revision(mounted_session).is_err());
        assert!(adapter.revision(retained).is_err());
        assert!(state.editor_bindings.is_empty());
        assert!(state.retained_editor_sessions.is_empty());
    }

    #[test]
    fn clean_unmounted_sessions_are_kept_only_for_open_tabs() {
        let project = legacy_project(PathBuf::from("/tmp/session-tab-retention.parchmint"), 121);
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let window = desktop.project_windows[&project.window];
        let adapter = Arc::new(
            EditorIcedAdapter::new(parchmint_editor_iced::EditorIcedConfig::default()).unwrap(),
        );
        let open_document = parchmint_domain::DocumentId::from_bytes([121; 16]);
        let closed_document = parchmint_domain::DocumentId::from_bytes([122; 16]);
        let open_session =
            block_on(adapter.open(CanonicalDocumentLoad::new(open_document, "open")));
        let closed_session =
            block_on(adapter.open(CanonicalDocumentLoad::new(closed_document, "closed")));
        let state = install_fixture_workspace(&mut desktop, window);
        state.project.editor = Some(adapter.clone());
        state
            .workspace
            .as_mut()
            .unwrap()
            .editor_mut()
            .update(crate::EditorMessage::OpenTab {
                pane: EditorPane::Primary,
                tab: crate::TabSpec::new(stable_id_string(open_document.as_bytes()), "Open"),
            });
        state
            .retained_editor_sessions
            .insert(open_document, open_session.clone());
        state
            .retained_editor_sessions
            .insert(closed_document, closed_session.clone());
        NativeDesktop::prune_durable_unmounted_sessions(state);
        assert!(adapter.revision(open_session).is_ok());
        assert!(adapter.revision(closed_session).is_err());
        NativeDesktop::teardown_editor_sessions(state);
    }

    #[test]
    fn local_find_uses_scalar_ranges_case_options_and_word_boundaries() {
        assert_eq!(
            local_find_matches("Harbor harbor harbors", "harbor", false, true),
            vec![crate::FindMatch::new(0, 6), crate::FindMatch::new(7, 13)]
        );
        assert_eq!(
            local_find_matches("Ωmega harbor", "harbor", true, false),
            vec![crate::FindMatch::new(6, 12)]
        );
        assert!(local_find_matches("Harbor", "harbor", true, false).is_empty());
    }

    #[test]
    fn link_editor_command_routes_the_current_selection_and_target() {
        let selection = EditorSelection::new(4.into(), 11.into());
        assert_eq!(
            set_link_command(selection, Some("https://example.com".to_owned())),
            EditorCommandKind::SetLink {
                range: selection,
                target: Some("https://example.com".to_owned()),
            }
        );
        assert_eq!(
            set_link_command(selection, None),
            EditorCommandKind::SetLink {
                range: selection,
                target: None,
            }
        );
    }

    fn clipboard_fixture(
        body: &str,
        selection: EditorSelection,
        intent: MountedEditorClipboardIntent,
    ) -> (
        Arc<EditorIcedAdapter>,
        MountedEditorBinding,
        NativeClipboardRequest,
    ) {
        let adapter = Arc::new(
            EditorIcedAdapter::new(parchmint_editor_iced::EditorIcedConfig::default())
                .expect("clipboard adapter"),
        );
        let window = WindowCapability::new(51, 3);
        let view = ViewId::from_bytes([52; 16]);
        let binding = MountedEditorBinding::mount(
            adapter.as_ref(),
            MountedEditorBindingConfig::new(
                MountedEditorSession::Open(CanonicalDocumentLoad::new(
                    parchmint_editor_api::DocumentId::from_bytes([53; 16]),
                    body,
                )),
                window,
                view,
                EditorViewport::new(320.0, 240.0).expect("clipboard viewport"),
                parchmint_editor_iced::EditorSurfaceTheme::light(),
            ),
        )
        .expect("mounted clipboard binding");
        let session = binding.session();
        adapter
            .execute(
                session.clone(),
                EditorCommandOrigin::new(view),
                AdapterEditorCommand::new(
                    EditorRevision::default(),
                    EditorCommandKind::SetSelection { selection },
                ),
            )
            .expect("clipboard selection");
        let project_session = parchmint_ui_api::ProjectSessionRegistry::new().register(51);
        let request = NativeClipboardRequest {
            capability: window,
            project_session,
            pane: EditorPane::Primary,
            view,
            editor_session: session,
            revision: EditorRevision::default(),
            selection,
            intent,
        };
        (adapter, binding, request)
    }

    #[test]
    fn successful_cut_deletes_only_after_write_and_returns_persistence_revision() {
        let (adapter, binding, request) = clipboard_fixture(
            "<p>Hello <strong>world</strong></p>",
            EditorSelection::new(6.into(), 11.into()),
            MountedEditorClipboardIntent::Cut,
        );
        assert_eq!(
            block_on(adapter.project(request.editor_session.clone(), 0.into()))
                .expect("pre-write projection")
                .body(),
            "<p>Hello <strong>world</strong></p>"
        );

        let mutation = apply_completed_cut(adapter.as_ref(), &binding, &request, Ok(()))
            .expect("successful clipboard write permits cut")
            .expect("cut mutation signal");

        assert_eq!(mutation.revision, EditorRevision::from(1));
        assert_eq!(
            block_on(adapter.project(request.editor_session.clone(), mutation.revision))
                .expect("cut projection")
                .body(),
            "<p>Hello </p>"
        );
    }

    #[test]
    fn failed_cut_write_leaves_document_and_revision_unchanged() {
        let (adapter, binding, request) = clipboard_fixture(
            "<p>Hello world</p>",
            EditorSelection::new(6.into(), 11.into()),
            MountedEditorClipboardIntent::Cut,
        );

        assert!(
            apply_completed_cut(
                adapter.as_ref(),
                &binding,
                &request,
                Err("clipboard unavailable".into()),
            )
            .is_err()
        );
        assert_eq!(
            adapter
                .revision(request.editor_session.clone())
                .expect("unchanged revision"),
            EditorRevision::default()
        );
        assert_eq!(
            block_on(adapter.project(request.editor_session.clone(), 0.into()))
                .expect("unchanged projection")
                .body(),
            "<p>Hello world</p>"
        );
    }

    #[test]
    fn untrusted_rich_paste_retains_supported_marks_and_reports_omissions() {
        let (adapter, binding, request) = clipboard_fixture(
            "<p></p>",
            EditorSelection::default(),
            MountedEditorClipboardIntent::Paste,
        );
        let source = UntrustedClipboardContent::empty()
            .with_html("<p><strong>Keep</strong><script>drop()</script><img src=x></p>");

        let mutation = apply_completed_paste(adapter.as_ref(), &binding, &request, &source)
            .expect("sanitized paste")
            .expect("paste mutation signal");
        let projection =
            block_on(adapter.project(request.editor_session.clone(), mutation.revision))
                .expect("pasted projection");
        assert_eq!(projection.body(), "<p><strong>Keep</strong></p>");
        assert_eq!(projection.semantic().plain_text(), "Keep");
        assert_eq!(projection.semantic().blocks()[0].marks().len(), 1);
        assert_eq!(
            mutation.feedback.as_deref(),
            Some("Pasted supported content; removed unsafe content and omitted 1 image.")
        );
    }

    #[test]
    fn paste_without_formatting_uses_plain_text_when_html_is_available() {
        let (adapter, binding, request) = clipboard_fixture(
            "<p></p>",
            EditorSelection::default(),
            MountedEditorClipboardIntent::PasteWithoutFormatting,
        );
        let source = UntrustedClipboardContent::empty()
            .with_plain_text("Keep")
            .with_html("<strong>Keep</strong>");
        let mutation = apply_completed_paste(adapter.as_ref(), &binding, &request, &source)
            .expect("plain paste")
            .expect("paste mutation signal");
        let projection =
            block_on(adapter.project(request.editor_session.clone(), mutation.revision))
                .expect("pasted projection");
        assert_eq!(projection.body(), "<p>Keep</p>");
        assert!(projection.semantic().blocks()[0].marks().is_empty());
    }

    #[test]
    fn clipboard_completion_rejects_stale_window_session_and_editor_revision() {
        let (adapter, binding, request) = clipboard_fixture(
            "<p>base</p>",
            EditorSelection::default(),
            MountedEditorClipboardIntent::Paste,
        );
        assert!(
            validate_clipboard_identity(
                request.capability,
                request.project_session,
                &binding,
                &request,
            )
            .is_ok()
        );
        assert!(
            validate_clipboard_identity(
                WindowCapability::new(request.capability.window_id(), 99),
                request.project_session,
                &binding,
                &request,
            )
            .is_err()
        );
        let stale_project = parchmint_ui_api::ProjectSessionRegistry::new().register(99);
        assert!(
            validate_clipboard_identity(request.capability, stale_project, &binding, &request,)
                .is_err()
        );

        adapter
            .input_en_us(request.editor_session.clone(), request.view, "new ")
            .expect("intervening editor mutation");
        let before = block_on(adapter.project(request.editor_session.clone(), 1.into()))
            .expect("intervening projection")
            .body()
            .to_owned();
        assert!(
            apply_completed_paste(
                adapter.as_ref(),
                &binding,
                &request,
                &UntrustedClipboardContent::empty().with_plain_text("stale"),
            )
            .is_err()
        );
        assert_eq!(
            block_on(adapter.project(request.editor_session.clone(), 1.into()))
                .expect("unchanged stale projection")
                .body(),
            before
        );
    }

    #[test]
    fn global_replacement_maps_indexed_plain_text_ranges_back_into_html() {
        let document = parchmint_domain::DocumentId::from_bytes([4; 16]);
        let node = parchmint_domain::NodeId::from_bytes([3; 16]);
        let mut project =
            parchmint_domain::Project::new(parchmint_domain::ProjectId::from_bytes([1; 16]));
        project
            .nodes
            .try_insert_document(
                node,
                document,
                parchmint_domain::NodeId::manuscript_root(),
                0,
                "Chapter",
            )
            .expect("replacement fixture document inserts");
        let snapshot = parchmint_ui_api::ProjectSnapshot {
            project,
            document_summaries: Vec::new(),
            documents: vec![parchmint_application::DocumentSnapshot {
                comments: Vec::new(),
                document_id: document,
                body: "<p>harbor harbor</p>".to_owned(),
                revision: EditorRevision::from(3),
                visibility: parchmint_application::DocumentVisibility::Open,
            }],
            styles_css: String::new(),
        };
        let document_id = stable_id_string(document.as_bytes());
        let block_id = stable_id_string(&[9; 16]);
        // The indexed projection inserts a space for the opening and closing
        // tags, so these positions deliberately differ from HTML offsets.
        let first = format!("{document_id}:{block_id}:Body:1:7:3");
        let second = format!("{document_id}:{block_id}:Body:8:14:3");
        let results = vec![
            crate::GlobalSearchResult {
                document_id: document_id.clone(),
                match_id: first.clone(),
                prefix: " ".to_owned(),
                matching_text: "harbor".to_owned(),
                suffix: " harbor ".to_owned(),
                indexed_revision: 3,
            },
            crate::GlobalSearchResult {
                document_id,
                match_id: second.clone(),
                prefix: " harbor ".to_owned(),
                matching_text: "harbor".to_owned(),
                suffix: " ".to_owned(),
                indexed_revision: 3,
            },
        ];

        let selection = replacement_selection(&snapshot, &results, &[first, second], "port")
            .expect("current body matches build a replacement selection");

        assert_eq!(selection.edits.len(), 1);
        assert_eq!(selection.edits[0].expected_body, "<p>harbor harbor</p>");
        assert_eq!(selection.edits[0].replacement_body, "<p>port port</p>");
    }

    #[test]
    fn resume_skips_the_launcher_and_failed_resume_restores_it() {
        for succeeds in [true, false] {
            let project = legacy_project(PathBuf::from("/tmp/resume.parchmint"), 83);
            let result = if succeeds {
                NativeProjectOpenResult::Opened(project.clone())
            } else {
                NativeProjectOpenResult::Locked
            };
            let mut callbacks = RecordingCallbacks::opening(result);
            callbacks.resume = true;
            let (mut desktop, task) = NativeDesktop::boot(NativeDesktopStartup {
                appearance: ResolvedAppearance::Light,
                appearance_mode: AppearanceMode::Light,
                recent_projects: vec![PreferenceRecentProject::new(
                    "Resume",
                    project.project.to_string_lossy(),
                    1,
                )],
                projects: vec![],
                locked_project: None,
                capture: None,
                callbacks: Arc::new(callbacks),
            });
            assert!(desktop.windows.is_empty());
            complete_task(&mut desktop, task);
            assert_eq!(desktop.windows.len(), 1);
            assert_eq!(
                desktop
                    .windows
                    .values()
                    .any(|window| matches!(window, NativeWindow::Launcher)),
                !succeeds
            );
            assert_eq!(desktop.status.is_some(), !succeeds);
            assert!(!desktop.opening_project);
        }
    }

    #[test]
    fn boot_opens_only_the_requested_project_windows() {
        let project = NativeProjectWindow {
            project: PathBuf::from("/tmp/novel.parchmint"),
            window: WindowCapability::new(4, 1),
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(4),
            project_ui: None,
            editor: None,
        };
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));

        let (desktop, _open_tasks) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Dark,
            appearance_mode: AppearanceMode::Dark,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });

        assert_eq!(desktop.windows.len(), 1);
        assert_eq!(desktop.project_windows.len(), 1);
        assert!(desktop.project_windows.contains_key(&project.window));
        assert_eq!(desktop.appearance, ResolvedAppearance::Dark);
        assert_eq!(
            callbacks
                .created
                .lock()
                .expect("created windows mutex poisoned")
                .as_slice(),
            [project.window]
        );
    }

    #[test]
    fn launcher_project_open_uses_the_desktop_callback_and_adds_the_native_window() {
        let project = NativeProjectWindow {
            project: PathBuf::from("/tmp/routed.parchmint"),
            window: WindowCapability::new(7, 2),
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(7),
            project_ui: None,
            editor: None,
        };
        let callbacks = Arc::new(RecordingCallbacks::opening(
            NativeProjectOpenResult::Opened(project.clone()),
        ));
        let (mut desktop, _open_tasks) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });
        let _pending_open = desktop.route_project_open(project.project.clone());
        assert!(desktop.opening_project);
        assert_eq!(desktop.windows.len(), 1);
        let _open_task = desktop.update(Message::ProjectOpenFinished {
            project: project.project.clone(),
            result: Ok(NativeProjectOpenResult::Opened(project.clone())),
        });

        assert!(desktop.project_windows.contains_key(&project.window));
        assert_eq!(desktop.windows.len(), 1);
        assert!(
            desktop
                .windows
                .values()
                .all(|window| matches!(window, NativeWindow::Project(_)))
        );
        assert!(desktop.status.is_none());
        assert!(!desktop.opening_project);
    }

    #[test]
    fn missing_recent_project_shows_an_error_without_starting_an_open_operation() {
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _open_tasks) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks,
        });
        let missing = std::env::temp_dir().join(format!(
            "parchmint-missing-recent-project-{}",
            std::process::id()
        ));
        assert!(!missing.exists());
        let expected = format!(
            "The project at {} is no longer available. It may have been moved or deleted.",
            missing.display()
        );

        let _task = desktop.update(Message::OpenRecentProject(missing.clone()));

        assert!(!desktop.opening_project);
        assert_eq!(desktop.status.as_deref(), Some(expected.as_str()));
        let mut simulator = Simulator::<Message>::with_size(
            Settings::default(),
            Size::new(900.0, 620.0),
            launcher_surface(
                &[],
                desktop.launcher.new_project(),
                false,
                false,
                Some(expected.clone()),
                None,
            ),
        );
        assert!(simulator.find(expected.as_str()).is_ok());
    }

    #[test]
    fn system_appearance_stream_is_conditional_and_dropped_when_mode_becomes_fixed() {
        let system = streamed_appearance_subscription(
            AppearanceMode::System,
            drop_counting_appearance_stream,
        );
        let fixed =
            streamed_appearance_subscription(AppearanceMode::Dark, drop_counting_appearance_stream);
        assert_eq!(
            iced_test::runtime::futures::subscription::into_recipes(system).len(),
            1
        );
        assert!(iced_test::runtime::futures::subscription::into_recipes(fixed).is_empty());

        APPEARANCE_STREAM_DROPS.store(0, Ordering::Relaxed);
        let mut tracker = iced_test::runtime::futures::subscription::Tracker::new();
        let (sender, _receiver) = iced::futures::channel::mpsc::channel(1);
        let running = tracker.update(
            iced_test::runtime::futures::subscription::into_recipes(
                streamed_appearance_subscription(
                    AppearanceMode::System,
                    drop_counting_appearance_stream,
                ),
            )
            .into_iter(),
            sender.clone(),
        );
        assert_eq!(running.len(), 1);
        assert_eq!(APPEARANCE_STREAM_DROPS.load(Ordering::Relaxed), 0);

        let canceled = tracker.update(
            iced_test::runtime::futures::subscription::into_recipes(
                streamed_appearance_subscription(
                    AppearanceMode::Light,
                    drop_counting_appearance_stream,
                ),
            )
            .into_iter(),
            sender,
        );
        assert!(canceled.is_empty());
        block_on(running.into_iter().next().expect("appearance execution"));
        assert_eq!(APPEARANCE_STREAM_DROPS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn fixed_mode_ignores_system_events_without_starting_callback_work() {
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _boot) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Dark,
            appearance_mode: AppearanceMode::Dark,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });

        let task = desktop.update(Message::SystemAppearanceObserved(SystemAppearance::Light));

        assert!(iced_test::runtime::task::into_stream(task).is_none());
        assert_eq!(desktop.appearance, ResolvedAppearance::Dark);
        assert!(
            callbacks
                .system_appearances
                .lock()
                .expect("system appearances mutex poisoned")
                .is_empty()
        );
    }

    #[test]
    fn zoom_updates_logical_layout_and_failed_preferences_leave_it_unchanged() {
        let mut registry = parchmint_ui_api::ProjectSessionRegistry::new();
        let (mut desktop, _) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Dark,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![NativeProjectWindow {
                project: PathBuf::from("/tmp/zoom.parchmint"),
                window: WindowCapability::new(11, 1),
                session: registry.register(11),
                project_ui: None,
                editor: None,
            }],
            locked_project: None,
            capture: None,
            callbacks: Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked)),
        });
        let id = *desktop.windows.keys().next().unwrap();
        install_fixture_workspace(&mut desktop, id);
        let _ = desktop.update(Message::ZoomFinished {
            value: 150,
            result: Ok(()),
        });
        let NativeWindow::Project(state) = &desktop.windows[&id] else {
            panic!("project")
        };
        assert_eq!(state.shell.layout().requested_width(), 853);
        assert_eq!(
            state
                .workspace
                .as_ref()
                .unwrap()
                .settings()
                .ui_zoom_percent(),
            150
        );
        let _ = desktop.update(Message::ZoomFinished {
            value: 75,
            result: Err("disk full".into()),
        });
        assert_eq!(desktop.ui_zoom_percent, 150);
    }

    #[test]
    fn one_appearance_result_rethemes_launcher_and_every_project_window() {
        let mut registry = parchmint_ui_api::ProjectSessionRegistry::new();
        let projects = vec![
            NativeProjectWindow {
                project: PathBuf::from("/tmp/first.parchmint"),
                window: WindowCapability::new(11, 1),
                session: registry.register(11),
                project_ui: None,
                editor: None,
            },
            NativeProjectWindow {
                project: PathBuf::from("/tmp/second.parchmint"),
                window: WindowCapability::new(12, 1),
                session: registry.register(12),
                project_ui: None,
                editor: None,
            },
        ];
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _open_tasks) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects,
            locked_project: None,
            capture: None,
            callbacks,
        });

        let windows: Vec<_> = desktop.windows.keys().copied().collect();
        for &id in &windows {
            install_fixture_workspace(&mut desktop, id)
                .shell
                .select_destination(RibbonDestination::Settings);
        }
        let _appearance = desktop.update(Message::AppearanceFinished {
            mode: AppearanceMode::Dark,
            result: Ok(ResolvedAppearance::Dark),
        });

        assert_eq!(desktop.appearance, ResolvedAppearance::Dark);
        let expected = ParchMintTheme::new(ResolvedAppearance::Dark).iced_theme();
        for id in desktop.windows.keys().copied() {
            assert_eq!(desktop.theme(id), expected);
            let NativeWindow::Project(state) = &desktop.windows[&id] else {
                panic!("project")
            };
            assert_eq!(
                state.workspace.as_ref().unwrap().settings().appearance(),
                AppearanceMode::Dark
            );
        }

        // A failed save must not select the unsaved mode or silently disappear
        // into launcher-only status. Exercise the actual Settings message path.
        let pending = desktop.update_project_surface(
            windows[0],
            ProjectSurfaceMessage::Project(ProjectMessage::SetAppearance(AppearanceMode::Light)),
        );
        for &id in &windows {
            let NativeWindow::Project(state) = &desktop.windows[&id] else {
                panic!("project")
            };
            assert_eq!(
                state.workspace.as_ref().unwrap().settings().appearance(),
                AppearanceMode::Dark
            );
        }
        complete_task(&mut desktop, pending);
        assert_eq!(desktop.appearance, ResolvedAppearance::Dark);
        for &id in &windows {
            let mut surface = Simulator::<Message>::with_size(
                Settings::default(),
                Size::new(1280.0, 720.0),
                desktop.view(id),
            );
            assert!(surface.find("Appearance").is_ok());
            assert!(
                surface
                    .find("Could not change appearance: appearance settings are unavailable")
                    .is_ok()
            );
        }
    }

    #[test]
    fn ordered_system_events_retheme_all_windows_only_when_the_controller_accepts_them() {
        let mut registry = parchmint_ui_api::ProjectSessionRegistry::new();
        let projects = vec![
            NativeProjectWindow {
                project: PathBuf::from("/tmp/system-first.parchmint"),
                window: WindowCapability::new(21, 1),
                session: registry.register(21),
                project_ui: None,
                editor: None,
            },
            NativeProjectWindow {
                project: PathBuf::from("/tmp/system-second.parchmint"),
                window: WindowCapability::new(22, 1),
                session: registry.register(22),
                project_ui: None,
                editor: None,
            },
        ];
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _open_tasks) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects,
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });
        *callbacks
            .system_appearance_result
            .lock()
            .expect("system appearance result mutex poisoned") = Ok(Some(ResolvedAppearance::Dark));

        let _event = desktop.update(Message::SystemAppearanceObserved(SystemAppearance::Dark));
        let _completion = desktop.update(Message::SystemAppearanceChangedFinished {
            generation: 1,
            result: Ok(Some(ResolvedAppearance::Dark)),
        });
        assert_eq!(desktop.appearance, ResolvedAppearance::Dark);
        let expected = ParchMintTheme::new(ResolvedAppearance::Dark).iced_theme();
        for id in desktop.windows.keys().copied() {
            assert_eq!(desktop.theme(id), expected);
        }

        *callbacks
            .system_appearance_result
            .lock()
            .expect("system appearance result mutex poisoned") = Ok(None);
        let _system_only =
            desktop.update(Message::SystemAppearanceObserved(SystemAppearance::Light));
        let _completion = desktop.update(Message::SystemAppearanceChangedFinished {
            generation: 2,
            result: Ok(None),
        });
        let _duplicate = desktop.update(Message::SystemAppearanceObserved(SystemAppearance::Dark));

        assert_eq!(desktop.appearance, ResolvedAppearance::Dark);
        assert_eq!(desktop.last_appearance_generation, 3);
    }

    #[test]
    fn direct_project_start_has_no_launcher_and_closing_it_exits() {
        let project = NativeProjectWindow {
            project: PathBuf::from("/tmp/shutdown-actions.parchmint"),
            window: WindowCapability::new(71, 1),
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(71),
            project_ui: None,
            editor: None,
        };
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _boot) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone()],
            locked_project: None,
            capture: None,
            callbacks,
        });
        let project_window = desktop.project_windows[&project.window];
        assert_eq!(desktop.windows.len(), 1);
        let (closed, exits) = native_close_actions(desktop.finish_close(project_window));
        assert_eq!(closed, vec![project_window]);
        assert_eq!(exits, 1);
        assert!(desktop.windows.is_empty());
    }

    #[test]
    fn final_save_completion_controls_when_a_project_window_is_removed() {
        let project = NativeProjectWindow {
            project: PathBuf::from("/tmp/closing.parchmint"),
            window: WindowCapability::new(8, 3),
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(8),
            project_ui: None,
            editor: None,
        };
        let other = NativeProjectWindow {
            project: PathBuf::from("/tmp/stays-open.parchmint"),
            window: WindowCapability::new(9, 1),
            session: parchmint_ui_api::ProjectSessionRegistry::new().register(9),
            project_ui: None,
            editor: None,
        };
        let callbacks = Arc::new(RecordingCallbacks::opening(NativeProjectOpenResult::Locked));
        let (mut desktop, _open_tasks) = NativeDesktop::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::System,
            recent_projects: Vec::new(),
            projects: vec![project.clone(), other.clone()],
            locked_project: None,
            capture: None,
            callbacks: callbacks.clone(),
        });
        let native_window = desktop.project_windows[&project.window];
        desktop.closing_windows.insert(native_window);

        let _failed_close = desktop.update(Message::ProjectCloseFinished {
            window: native_window,
            result: Err("save failed".to_owned()),
        });
        assert!(desktop.windows.contains_key(&native_window));
        assert!(!desktop.closing_windows.contains(&native_window));
        assert_eq!(
            desktop
                .close_failures
                .get(&project.window)
                .map(String::as_str),
            Some("save failed")
        );
        assert!(!desktop.close_failures.contains_key(&other.window));

        let _cancel = desktop.update(Message::CancelClose(native_window));
        assert!(!desktop.close_failures.contains_key(&project.window));

        let _failed_again = desktop.update(Message::ProjectCloseFinished {
            window: native_window,
            result: Err("save failed again".to_owned()),
        });
        assert_eq!(
            desktop
                .close_failures
                .get(&project.window)
                .map(String::as_str),
            Some("save failed again")
        );

        desktop.closing_windows.insert(native_window);
        let _successful_close = desktop.update(Message::ProjectCloseFinished {
            window: native_window,
            result: Ok(ProjectionRun {
                projected: BTreeMap::new(),
                result: Ok(CloseCompletion {
                    snapshot: None,
                    result: Ok(()),
                }),
            }),
        });
        assert!(!desktop.windows.contains_key(&native_window));
        assert!(!desktop.project_windows.contains_key(&project.window));
        assert_eq!(
            callbacks
                .destroyed
                .lock()
                .expect("destroyed windows mutex poisoned")
                .as_slice(),
            [project.window]
        );
        assert!(desktop.project_windows.contains_key(&other.window));
    }

    #[test]
    fn recent_project_timestamp_is_rendered_as_a_date_and_time() {
        assert_eq!(
            format_last_opened(1_704_067_140),
            "on 2023-12-31 at 23:59 UTC"
        );
        assert_eq!(format_last_opened(0), "at an unknown time");
    }
}
