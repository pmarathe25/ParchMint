use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, mpsc};

use parchmint_editor_api::{
    AsyncResult, BlockId, CanonicalCommentAnchor, CanonicalDocumentLoad, CanonicalProjection,
    CommentDecoration, CommentId, DocumentPosition, EditorAdapter, EditorCapabilities,
    EditorClipboardContent, EditorCommand, EditorCommandKind, EditorCommandOrigin, EditorError,
    EditorEvent, EditorRevision, EditorSelection, EditorViewState, EventStream,
    ProjectDocumentOperation, SearchDecoration, SelectionGeometry, SemanticFragment,
    SemanticFragmentBlock, SemanticInlineMark, SemanticMarkRange, SharedEditorSession,
    SpellcheckDecoration, StyleCatalogProjection, ViewHostCapability, ViewId,
};
use parchmint_editor_core::paste::{
    PasteBlockKind, PasteMarkKind, PasteSource, SanitizedPaste, sanitize_paste,
};
use parchmint_editor_core::{AppliedEditorChange, EditorCoreSession, PreparedEditorProjection};
use parchmint_platform_api::{UntrustedClipboardContent, WindowCapability};

use crate::layout::{BlockLayoutGeometry, EditorLayoutMetrics, EditorViewport, VisibleEditorBlock};
use crate::text_context::{EditorTextContext, bounded_text_context};

/// Number of exact canonical revisions retained by the adapter for projections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionBudget {
    pub retained_revisions: usize,
}

impl Default for ProjectionBudget {
    fn default() -> Self {
        Self {
            retained_revisions: 8,
        }
    }
}

/// Hard bounds for adapter-owned sessions, mounted views, layout caches, and paste input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorResourceLimits {
    pub max_sessions: usize,
    pub max_views_per_session: usize,
    pub max_visible_blocks_per_view: usize,
    pub max_clipboard_bytes: usize,
    pub max_clipboard_scalars: usize,
    pub max_clipboard_html_bytes: usize,
    pub max_clipboard_html_tags: usize,
}

impl Default for EditorResourceLimits {
    fn default() -> Self {
        Self {
            max_sessions: 64,
            max_views_per_session: 2,
            max_visible_blocks_per_view: 64,
            max_clipboard_bytes: 4_000_000,
            max_clipboard_scalars: 1_000_000,
            max_clipboard_html_bytes: 4_000_000,
            max_clipboard_html_tags: 4_096,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardPasteFormat {
    RichText,
    PlainText,
}

/// Construction settings expressed entirely in ParchMint-owned values.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EditorIcedConfig {
    pub projection_budget: ProjectionBudget,
    pub resource_limits: EditorResourceLimits,
    pub layout_metrics: EditorLayoutMetrics,
}

/// Invalid resource or layout settings detected before the adapter starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorStartupError {
    reason: &'static str,
}

impl fmt::Display for EditorStartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason)
    }
}

impl Error for EditorStartupError {}

/// Pixel-local state owned by one mounted host, never by the shared editor core.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MountedViewPresentation {
    pub pixel_scroll_y: f32,
    pub focused: bool,
    pub viewport: EditorViewport,
}

impl MountedViewPresentation {
    pub fn new(viewport: EditorViewport) -> Self {
        Self {
            pixel_scroll_y: 0.0,
            focused: false,
            viewport,
        }
    }

    fn validate(self) -> Result<(), EditorError> {
        if !self.pixel_scroll_y.is_finite() || self.pixel_scroll_y < 0.0 {
            return Err(invalid("pixel scroll must be nonnegative and finite"));
        }
        EditorViewport::new(self.viewport.width, self.viewport.height).map_err(invalid)?;
        Ok(())
    }
}

/// Read-only ParchMint state for a mounted pane after its latest frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MountedViewSnapshot {
    pub window: WindowCapability,
    pub view: ViewId,
    pub presentation: MountedViewPresentation,
    pub rendered_revision: EditorRevision,
    pub visible_layouts: usize,
}

/// One block layout performed for one mounted view during a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRelayout {
    pub view: ViewId,
    pub block: BlockId,
}

/// Deterministic work applied at one adapter frame boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorFrameReport {
    revision: EditorRevision,
    relayouts: Vec<BlockRelayout>,
}

impl EditorFrameReport {
    pub const fn revision(&self) -> EditorRevision {
        self.revision
    }

    pub fn relayouts(&self) -> &[BlockRelayout] {
        &self.relayouts
    }
}

#[derive(Clone)]
struct HostRecord {
    window: WindowCapability,
    view: ViewId,
    mounted: bool,
}

struct CachedLayout {
    input: VisibleEditorBlock,
    geometry: BlockLayoutGeometry,
}

struct MountedView {
    host: ViewHostCapability,
    window: WindowCapability,
    presentation: MountedViewPresentation,
    rendered_revision: EditorRevision,
    layouts: BTreeMap<BlockId, CachedLayout>,
    search: Vec<SearchDecoration>,
    spellcheck: Vec<SpellcheckDecoration>,
    active_comment: Option<CommentId>,
}

struct SessionRuntime {
    core: EditorCoreSession,
    views: BTreeMap<ViewId, MountedView>,
    pending_blocks: BTreeSet<BlockId>,
    projections: BTreeMap<EditorRevision, PreparedEditorProjection>,
    subscribers: Vec<mpsc::Sender<EditorEvent>>,
}

impl SessionRuntime {
    fn publish(&mut self, event: EditorEvent) {
        self.subscribers
            .retain(|sender| sender.send(event.clone()).is_ok());
    }
}

struct AdapterRuntime {
    next_session: u64,
    next_host: u64,
    hosts: BTreeMap<ViewHostCapability, HostRecord>,
    sessions: BTreeMap<SharedEditorSession, SessionRuntime>,
}

impl Default for AdapterRuntime {
    fn default() -> Self {
        Self {
            next_session: 1,
            next_host: 1,
            hosts: BTreeMap::new(),
            sessions: BTreeMap::new(),
        }
    }
}

impl AdapterRuntime {
    fn missing_session_error(&self, session: &SharedEditorSession) -> EditorError {
        // Successful opens issue contiguous tokens. Recognize closed sessions
        // without retaining their documents or an ever-growing tombstone set.
        if *session >= SharedEditorSession::new(1)
            && *session < SharedEditorSession::new(self.next_session)
        {
            EditorError::Closed
        } else {
            EditorError::UnknownSession
        }
    }

    fn session_mut(
        &mut self,
        session: &SharedEditorSession,
    ) -> Result<&mut SessionRuntime, EditorError> {
        let error = self.missing_session_error(session);
        self.sessions.get_mut(session).ok_or(error)
    }
}

/// The native Iced editor adapter. Its public surface contains no Iced or engine-native types.
#[derive(Clone)]
pub struct EditorIcedAdapter {
    config: EditorIcedConfig,
    runtime: Arc<Mutex<AdapterRuntime>>,
}

impl EditorIcedAdapter {
    pub fn new(config: EditorIcedConfig) -> Result<Self, EditorStartupError> {
        if config.projection_budget.retained_revisions == 0 {
            return Err(startup("at least one projection revision must be retained"));
        }
        if config.resource_limits.max_sessions == 0 {
            return Err(startup("at least one editor session must be allowed"));
        }
        if config.resource_limits.max_views_per_session < 2 {
            return Err(startup("the editor must allow two mounted views"));
        }
        if config.resource_limits.max_visible_blocks_per_view == 0 {
            return Err(startup("the visible-block cache must not be empty"));
        }
        if config.resource_limits.max_clipboard_bytes == 0 {
            return Err(startup("the clipboard byte limit must not be empty"));
        }
        if config.resource_limits.max_clipboard_scalars == 0 {
            return Err(startup("the clipboard scalar limit must not be empty"));
        }
        if config.resource_limits.max_clipboard_html_bytes == 0 {
            return Err(startup("the clipboard HTML byte limit must not be empty"));
        }
        if config.resource_limits.max_clipboard_html_tags == 0 {
            return Err(startup("the clipboard HTML tag limit must not be empty"));
        }
        config.layout_metrics.validate().map_err(startup)?;
        Ok(Self {
            config,
            runtime: Arc::new(Mutex::new(AdapterRuntime::default())),
        })
    }

    pub fn create_view_host(
        &self,
        window: WindowCapability,
        view: ViewId,
    ) -> Result<ViewHostCapability, EditorError> {
        let mut runtime = self.lock()?;
        let token = runtime.next_host;
        runtime.next_host = runtime
            .next_host
            .checked_add(1)
            .ok_or_else(|| invalid("view-host capability space exhausted"))?;
        let capability = ViewHostCapability::new(token);
        runtime.hosts.insert(
            capability,
            HostRecord {
                window,
                view,
                mounted: false,
            },
        );
        Ok(capability)
    }

    /// Opens a canonical core session with fallible validation for direct callers.
    pub fn open_session(
        &self,
        load: CanonicalDocumentLoad,
    ) -> Result<SharedEditorSession, EditorError> {
        let core = EditorCoreSession::open(load)?;
        let initial = core.prepare_projection();
        let mut runtime = self.lock()?;
        if runtime.sessions.len() >= self.config.resource_limits.max_sessions {
            return Err(invalid("editor session resource limit reached"));
        }
        let token = runtime.next_session;
        runtime.next_session = runtime
            .next_session
            .checked_add(1)
            .ok_or_else(|| invalid("editor session capability space exhausted"))?;
        let capability = SharedEditorSession::new(token);
        runtime.sessions.insert(
            capability.clone(),
            SessionRuntime {
                core,
                views: BTreeMap::new(),
                pending_blocks: BTreeSet::new(),
                projections: BTreeMap::from([(initial.revision(), initial)]),
                subscribers: Vec::new(),
            },
        );
        Ok(capability)
    }

    pub fn set_view_presentation(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        mut presentation: MountedViewPresentation,
    ) -> Result<(), EditorError> {
        presentation.validate()?;
        self.with_session(session, |state| {
            if !state.views.contains_key(&view) {
                return Err(EditorError::UnknownView { view });
            }
            if presentation.focused {
                for mounted in state.views.values_mut() {
                    mounted.presentation.focused = false;
                }
            }
            let mounted = state
                .views
                .get_mut(&view)
                .ok_or(EditorError::UnknownView { view })?;
            let geometry_changed = mounted.presentation.viewport != presentation.viewport
                || mounted.presentation.pixel_scroll_y != presentation.pixel_scroll_y;
            mounted.presentation = presentation;
            if geometry_changed {
                relayout_all(mounted, self.config.layout_metrics)?;
            }
            let maximum_scroll = mounted
                .layouts
                .values()
                .map(|cached| cached.geometry.max_scroll_y(presentation.viewport))
                .fold(0.0_f32, f32::max);
            if !mounted.layouts.is_empty() && presentation.pixel_scroll_y > maximum_scroll {
                presentation.pixel_scroll_y = maximum_scroll;
                mounted.presentation = presentation;
                relayout_all(mounted, self.config.layout_metrics)?;
            }
            Ok(())
        })
    }

    pub fn view_snapshot(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<MountedViewSnapshot, EditorError> {
        self.with_session(session, |state| {
            let mounted = state
                .views
                .get(&view)
                .ok_or(EditorError::UnknownView { view })?;
            Ok(MountedViewSnapshot {
                window: mounted.window,
                view,
                presentation: mounted.presentation,
                rendered_revision: mounted.rendered_revision,
                visible_layouts: mounted.layouts.len(),
            })
        })
    }

    /// Replaces the visible-plus-overscan cache and immediately lays out newly visible blocks.
    pub fn cache_visible_blocks(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        blocks: impl IntoIterator<Item = VisibleEditorBlock>,
    ) -> Result<Vec<BlockId>, EditorError> {
        let limit = self.config.resource_limits.max_visible_blocks_per_view;
        let mut retained_blocks = VecDeque::new();
        for block in blocks {
            if retained_blocks.len() == limit {
                retained_blocks.pop_front();
            }
            retained_blocks.push_back(block);
        }
        self.with_session(session, |state| {
            let mounted = state
                .views
                .get_mut(&view)
                .ok_or(EditorError::UnknownView { view })?;
            let retained = retained_blocks
                .iter()
                .map(VisibleEditorBlock::block)
                .collect::<BTreeSet<_>>();
            mounted.layouts.retain(|block, _| retained.contains(block));
            let mut laid_out = Vec::new();
            for input in retained_blocks {
                let block = input.block();
                let unchanged = mounted
                    .layouts
                    .get(&block)
                    .is_some_and(|cached| cached.input == input);
                if unchanged {
                    continue;
                }
                let geometry = layout_block(
                    &input,
                    mounted.presentation,
                    self.config.layout_metrics,
                    mounted.layouts.get(&block).map(|cached| &cached.geometry),
                )?;
                mounted
                    .layouts
                    .insert(block, CachedLayout { input, geometry });
                laid_out.push(block);
            }
            Ok(laid_out)
        })
    }

    /// Applies pending shared edits to every mounted view at the next frame boundary.
    pub fn next_frame(
        &self,
        session: SharedEditorSession,
    ) -> Result<EditorFrameReport, EditorError> {
        self.with_session(session, |state| {
            let revision = state.core.revision();
            let primary = state.core.primary_block();
            let projection = state.projections.get(&revision).ok_or_else(|| {
                invalid("current editor projection is unavailable from the retained budget")
            })?;
            let mut pending = std::mem::take(&mut state.pending_blocks);
            if !pending.is_empty() {
                // The primary cache entry contains the whole document, so
                // edits to new blocks must invalidate it in every view too.
                pending.insert(primary);
            }
            let mut relayouts = Vec::new();
            for (view, mounted) in &mut state.views {
                for block in &pending {
                    let Some(cached) = mounted.layouts.get_mut(block) else {
                        continue;
                    };
                    if *block == primary {
                        cached
                            .input
                            .update_semantic(projection.semantic(), state.core.style_catalog());
                    }
                    cached.geometry = layout_block(
                        &cached.input,
                        mounted.presentation,
                        self.config.layout_metrics,
                        Some(&cached.geometry),
                    )?;
                    relayouts.push(BlockRelayout {
                        view: *view,
                        block: *block,
                    });
                }
                mounted.rendered_revision = revision;
            }
            Ok(EditorFrameReport {
                revision,
                relayouts,
            })
        })
    }

    pub fn geometry(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        block: BlockId,
    ) -> Result<BlockLayoutGeometry, EditorError> {
        self.with_session(session, |state| {
            state
                .views
                .get(&view)
                .ok_or(EditorError::UnknownView { view })?
                .layouts
                .get(&block)
                .map(|cached| cached.geometry.clone())
                .ok_or_else(|| invalid("block is outside the visible layout cache"))
        })
    }

    /// Returns the current spelling ranges for one mounted view. The renderer
    /// uses this short-lived snapshot to draw decorations without exposing the
    /// adapter's retained view state.
    pub fn spellcheck_decorations(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<Vec<SpellcheckDecoration>, EditorError> {
        self.with_session(session, |state| {
            Ok(state
                .views
                .get(&view)
                .ok_or(EditorError::UnknownView { view })?
                .spellcheck
                .clone())
        })
    }

    pub fn comment_decorations(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<Vec<CommentDecoration>, EditorError> {
        self.with_session(session, |state| {
            let active = state
                .views
                .get(&view)
                .ok_or(EditorError::UnknownView { view })?
                .active_comment;
            let revision = state.core.revision();
            Ok(state
                .projections
                .get(&revision)
                .ok_or_else(|| {
                    invalid("current editor projection is unavailable from the retained budget")
                })?
                .comments()
                .iter()
                .filter_map(|thread| match &thread.anchor {
                    CanonicalCommentAnchor::Text {
                        range,
                        orphaned: false,
                        ..
                    } => Some(CommentDecoration::new(
                        thread.id,
                        *range,
                        active == Some(thread.id),
                    )),
                    CanonicalCommentAnchor::Document { .. }
                    | CanonicalCommentAnchor::Text { orphaned: true, .. } => None,
                })
                .collect())
        })
    }

    pub fn set_active_comment_decoration(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        comment: Option<CommentId>,
    ) -> Result<(), EditorError> {
        self.with_session(session, |state| {
            state
                .views
                .get_mut(&view)
                .ok_or(EditorError::UnknownView { view })?
                .active_comment = comment;
            Ok(())
        })
    }

    pub fn input_en_us(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        text: &str,
    ) -> Result<(), EditorError> {
        if text.is_empty() {
            return Err(invalid("text input must not be empty"));
        }
        if !text
            .chars()
            .all(|character| character.is_ascii_graphic() || matches!(character, ' ' | '\n' | '\t'))
        {
            return Err(invalid(
                "v1 editor input accepts en-US text, newline, and tab",
            ));
        }
        self.replace_selection(session, view, text)
    }

    /// Sanitizes caller-supplied untrusted clipboard data; it does not access an OS clipboard.
    pub fn paste_untrusted(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        source: &UntrustedClipboardContent,
    ) -> Result<SanitizedPaste, EditorError> {
        let paste = self.sanitize_clipboard(source, ClipboardPasteFormat::RichText)?;
        if !paste.text().is_empty() {
            let selection = self.selection(session.clone(), view)?;
            let revision = self.revision(session.clone())?;
            self.replace_sanitized_selection_at(session, view, selection, revision, &paste)?;
        }
        Ok(paste)
    }

    /// Applies untrusted clipboard data only if the session is still at the
    /// revision and selection captured before the asynchronous platform read.
    pub fn paste_untrusted_at(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        selection: EditorSelection,
        expected_revision: EditorRevision,
        source: &UntrustedClipboardContent,
    ) -> Result<SanitizedPaste, EditorError> {
        let paste = self.sanitize_clipboard(source, ClipboardPasteFormat::RichText)?;
        if !paste.text().is_empty() {
            self.replace_sanitized_selection_at(
                session,
                view,
                selection,
                expected_revision,
                &paste,
            )?;
        }
        Ok(paste)
    }

    /// Applies only the sanitized text representation of an untrusted
    /// clipboard read, even when the platform also supplied HTML.
    pub fn paste_untrusted_plain_at(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        selection: EditorSelection,
        expected_revision: EditorRevision,
        source: &UntrustedClipboardContent,
    ) -> Result<SanitizedPaste, EditorError> {
        let paste = self.sanitize_clipboard(source, ClipboardPasteFormat::PlainText)?;
        if !paste.text().is_empty() {
            self.replace_selection_at(session, view, selection, expected_revision, paste.text())?;
        }
        Ok(paste)
    }

    pub fn revision(&self, session: SharedEditorSession) -> Result<EditorRevision, EditorError> {
        self.with_session(session, |state| Ok(state.core.revision()))
    }

    /// Validates an owned selection attachment in its original shared session.
    /// Does not read, move, or replace a view's live selection.
    pub fn validate_text_attachment(
        &self,
        session: SharedEditorSession,
        captured_revision: EditorRevision,
        captured_range: EditorSelection,
        expected_text: &str,
    ) -> Result<(EditorRevision, EditorSelection), EditorError> {
        self.with_session(session, |state| {
            state
                .core
                .validate_text_attachment(captured_revision, captured_range, expected_text)
        })
    }

    pub fn active_inline_marks(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<Vec<SemanticInlineMark>, EditorError> {
        self.with_session(session, |state| state.core.active_inline_marks(view))
    }

    pub fn word_counts(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<(usize, Option<usize>), EditorError> {
        self.with_session(session, |state| {
            let projection = state
                .projections
                .get(&state.core.revision())
                .ok_or_else(|| invalid("current projection is unavailable"))?;
            Ok((
                projection.word_count(),
                state.core.selection_word_count(view)?,
            ))
        })
    }

    pub fn active_paragraph_format(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<parchmint_editor_api::ParagraphFormat, EditorError> {
        self.with_session(session, |state| state.core.active_paragraph_format(view))
    }

    pub fn caret_inline_marks(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<Vec<parchmint_editor_api::SemanticInlineMark>, EditorError> {
        self.with_session(session, |state| state.core.caret_inline_marks(view))
    }

    pub fn active_style(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<parchmint_editor_api::StyleId, EditorError> {
        self.with_session(session, |state| state.core.active_style(view))
    }

    /// Copies at most `max_chars` Unicode scalars around this view's caret.
    /// Partial words at the range boundaries are omitted. No layout or whole-
    /// document text buffer is built for background text services.
    pub fn text_context(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        max_chars: usize,
    ) -> Result<Option<EditorTextContext>, EditorError> {
        if max_chars == 0 {
            return Err(invalid("text context requires a positive character budget"));
        }
        self.with_session(session, |state| {
            let revision = state.core.revision();
            let caret = state.core.selection(view)?.end().value();
            let projection = state
                .projections
                .get(&revision)
                .ok_or_else(|| invalid("current editor projection is unavailable"))?;
            Ok(bounded_text_context(
                projection.semantic(),
                revision,
                caret,
                max_chars,
            ))
        })
    }

    /// Returns the complete initial cache entry for the session's primary block.
    ///
    /// Production hosts use this immediately after attaching a view, before a
    /// viewport is rendered. The editor core continues to own the primary-block
    /// identity and canonical body.
    pub fn primary_visible_block(
        &self,
        session: SharedEditorSession,
    ) -> Result<VisibleEditorBlock, EditorError> {
        self.with_session(session, |state| {
            let revision = state.core.revision();
            let projection = state.projections.get(&revision).ok_or_else(|| {
                invalid("current editor projection is unavailable from the retained budget")
            })?;
            Ok(VisibleEditorBlock::from_semantic_with_styles(
                state.core.primary_block(),
                projection.semantic(),
                DocumentPosition::default(),
                state.core.style_catalog(),
            ))
        })
    }

    fn replace_selection(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        text: &str,
    ) -> Result<(), EditorError> {
        let selection = self.selection(session.clone(), view)?;
        let revision = self.revision(session.clone())?;
        self.replace_selection_at(session, view, selection, revision, text)
    }

    fn replace_selection_at(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        selection: EditorSelection,
        revision: EditorRevision,
        text: &str,
    ) -> Result<(), EditorError> {
        let start = selection.start();
        let kind = if selection.is_collapsed() {
            EditorCommandKind::InsertText {
                at: start,
                text: text.to_owned(),
            }
        } else {
            EditorCommandKind::ReplaceRange {
                range: selection,
                text: text.to_owned(),
            }
        };
        self.execute(
            session.clone(),
            EditorCommandOrigin::new(view),
            EditorCommand::new(revision, kind),
        )?;
        let inserted = u64::try_from(text.chars().count())
            .map_err(|_| invalid("inserted text is too large"))?;
        let caret = start
            .value()
            .checked_add(inserted)
            .ok_or_else(|| invalid("inserted text position overflowed"))?;
        let revision = self.revision(session.clone())?;
        self.with_session(session, |state| {
            state.core.advance_input_caret(
                view,
                revision,
                EditorSelection::new(DocumentPosition::from(caret), DocumentPosition::from(caret)),
            )
        })
    }

    fn replace_sanitized_selection_at(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        selection: EditorSelection,
        revision: EditorRevision,
        paste: &SanitizedPaste,
    ) -> Result<(), EditorError> {
        if !paste.blocks().is_empty() {
            let characters = paste.text().chars().collect::<Vec<_>>();
            let blocks = paste
                .blocks()
                .iter()
                .map(|block| {
                    let start = usize::try_from(block.range.start().value())
                        .map_err(|_| invalid("sanitized block start is too large"))?;
                    let end = usize::try_from(block.range.end().value())
                        .map_err(|_| invalid("sanitized block end is too large"))?;
                    if start > end || end > characters.len() {
                        return Err(invalid("sanitized block range is invalid"));
                    }
                    let text = characters[start..end].iter().collect::<String>();
                    let marks = paste
                        .marks()
                        .iter()
                        .filter_map(|mark| {
                            let mark_start = usize::try_from(mark.range.start().value()).ok()?;
                            let mark_end = usize::try_from(mark.range.end().value()).ok()?;
                            let clipped_start = mark_start.max(start);
                            let clipped_end = mark_end.min(end);
                            (clipped_start < clipped_end).then(|| {
                                SemanticMarkRange::new(
                                    EditorSelection::new(
                                        ((clipped_start - start) as u64).into(),
                                        ((clipped_end - start) as u64).into(),
                                    ),
                                    paste_mark(&mark.kind),
                                )
                            })
                        })
                        .collect();
                    let kind = match block.kind {
                        PasteBlockKind::Paragraph => {
                            parchmint_editor_api::SemanticBlockKind::Paragraph
                        }
                        PasteBlockKind::UnorderedListItem => {
                            parchmint_editor_api::SemanticBlockKind::UnorderedListItem
                        }
                        PasteBlockKind::OrderedListItem => {
                            parchmint_editor_api::SemanticBlockKind::OrderedListItem
                        }
                        PasteBlockKind::BlockQuote => {
                            parchmint_editor_api::SemanticBlockKind::BlockQuote
                        }
                    };
                    Ok(SemanticFragmentBlock::new(kind, text, marks)
                        .with_list_depth(block.list_depth))
                })
                .collect::<Result<Vec<_>, EditorError>>()?;
            return self.execute(
                session,
                EditorCommandOrigin::new(view),
                EditorCommand::new(
                    revision,
                    EditorCommandKind::ReplaceRangeWithSemanticFragment {
                        range: selection,
                        fragment: SemanticFragment::new(blocks),
                    },
                ),
            );
        }
        let marks = paste
            .marks()
            .iter()
            .map(|mark| SemanticMarkRange::new(mark.range, paste_mark(&mark.kind)))
            .collect();
        self.execute(
            session.clone(),
            EditorCommandOrigin::new(view),
            EditorCommand::new(
                revision,
                EditorCommandKind::ReplaceRangeWithSemanticText {
                    range: selection,
                    text: paste.text().to_owned(),
                    marks,
                },
            ),
        )?;
        let inserted = u64::try_from(paste.text().chars().count())
            .map_err(|_| invalid("inserted text is too large"))?;
        let caret = selection
            .start()
            .value()
            .checked_add(inserted)
            .ok_or_else(|| invalid("inserted text position overflowed"))?;
        let revision = self.revision(session.clone())?;
        self.execute(
            session,
            EditorCommandOrigin::new(view),
            EditorCommand::new(
                revision,
                EditorCommandKind::SetSelection {
                    selection: EditorSelection::new(caret.into(), caret.into()),
                },
            ),
        )
    }

    fn sanitize_clipboard(
        &self,
        source: &UntrustedClipboardContent,
        format: ClipboardPasteFormat,
    ) -> Result<SanitizedPaste, EditorError> {
        let source = match format {
            ClipboardPasteFormat::RichText => source
                .html()
                .map(PasteSource::RichHtml)
                .or_else(|| source.plain_text().map(PasteSource::PlainText)),
            ClipboardPasteFormat::PlainText => source
                .plain_text()
                .map(PasteSource::PlainText)
                .or_else(|| source.html().map(PasteSource::RichHtml)),
        }
        .unwrap_or(PasteSource::PlainText(""));
        let raw = match source {
            PasteSource::PlainText(text) | PasteSource::RichHtml(text) => text,
        };
        if raw.len() > self.config.resource_limits.max_clipboard_bytes {
            return Err(invalid(
                "raw clipboard data exceeds the editor resource limit",
            ));
        }
        if let PasteSource::PlainText(text) = source
            && normalized_plain_text_exceeds_limit(
                text,
                self.config.resource_limits.max_clipboard_scalars,
            )
        {
            return Err(invalid(
                "sanitized clipboard text exceeds the editor resource limit",
            ));
        }
        if let PasteSource::RichHtml(html) = source {
            self.validate_rich_clipboard_limits(html)?;
        }
        let paste = sanitize_paste(source);
        if paste.text().chars().count() > self.config.resource_limits.max_clipboard_scalars {
            return Err(invalid(
                "sanitized clipboard text exceeds the editor resource limit",
            ));
        }
        Ok(paste)
    }

    fn validate_rich_clipboard_limits(&self, html: &str) -> Result<(), EditorError> {
        // Both raw limits are enforced before the sanitizer allocates or parses rich content.
        if html.len() > self.config.resource_limits.max_clipboard_html_bytes {
            return Err(invalid("raw clipboard HTML exceeds the editor byte limit"));
        }
        let mut tags = 0usize;
        for byte in html.bytes() {
            if byte == b'<' {
                tags += 1;
                if tags > self.config.resource_limits.max_clipboard_html_tags {
                    return Err(invalid("raw clipboard HTML exceeds the editor tag limit"));
                }
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, AdapterRuntime>, EditorError> {
        self.runtime
            .lock()
            .map_err(|_| invalid("editor adapter state is poisoned"))
    }

    fn with_session<T>(
        &self,
        session: SharedEditorSession,
        operation: impl FnOnce(&mut SessionRuntime) -> Result<T, EditorError>,
    ) -> Result<T, EditorError> {
        let mut runtime = self.lock()?;
        operation(runtime.session_mut(&session)?)
    }

    fn record_change(&self, state: &mut SessionRuntime, applied: &AppliedEditorChange) {
        if !applied.document_changed() {
            return;
        }
        state
            .pending_blocks
            .extend(applied.changed_blocks().iter().copied());
        let projection = state.core.prepare_projection();
        state.projections.insert(projection.revision(), projection);
        while state.projections.len() > self.config.projection_budget.retained_revisions {
            let Some(oldest) = state.projections.keys().next().copied() else {
                break;
            };
            state.projections.remove(&oldest);
        }
        state.publish(EditorEvent::DocumentChanged {
            revision: applied.revision(),
        });
    }
}

impl EditorAdapter for EditorIcedAdapter {
    fn open(&self, load: CanonicalDocumentLoad) -> AsyncResult<SharedEditorSession> {
        let session = self
            .open_session(load)
            .expect("EditorAdapter::open requires a valid canonical load within configured limits");
        Box::pin(async move { session })
    }

    fn attach_view(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        host: ViewHostCapability,
    ) -> Result<(), EditorError> {
        let mut runtime = self.lock()?;
        runtime.session_mut(&session)?;
        let host_record = runtime
            .hosts
            .get(&host)
            .cloned()
            .ok_or_else(|| invalid("unknown editor view-host capability"))?;
        if host_record.view != view {
            return Err(invalid("view-host capability belongs to a different view"));
        }
        if host_record.mounted {
            return Err(invalid("view-host capability is already mounted"));
        }
        {
            let state = runtime.session_mut(&session)?;
            if state.views.len() >= self.config.resource_limits.max_views_per_session {
                return Err(invalid("mounted view resource limit reached"));
            }
            state.core.attach_view(view)?;
            state.views.insert(
                view,
                MountedView {
                    host,
                    window: host_record.window,
                    presentation: MountedViewPresentation::new(
                        EditorViewport::new(640.0, 480.0).expect("default viewport is valid"),
                    ),
                    rendered_revision: state.core.revision(),
                    layouts: BTreeMap::new(),
                    search: Vec::new(),
                    spellcheck: Vec::new(),
                    active_comment: None,
                },
            );
            state.publish(EditorEvent::ViewAttached { view });
        }
        runtime
            .hosts
            .get_mut(&host)
            .expect("host was resolved above")
            .mounted = true;
        Ok(())
    }

    fn detach_view(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<EditorViewState, EditorError> {
        let mut runtime = self.lock()?;
        let (host, detached) = {
            let state = runtime.session_mut(&session)?;
            let mounted = state
                .views
                .remove(&view)
                .ok_or(EditorError::UnknownView { view })?;
            let detached = state.core.detach_view(view)?;
            state.publish(EditorEvent::ViewDetached { view });
            (mounted.host, detached)
        };
        if let Some(host) = runtime.hosts.get_mut(&host) {
            host.mounted = false;
        }
        Ok(detached)
    }

    fn execute(
        &self,
        session: SharedEditorSession,
        origin: EditorCommandOrigin,
        command: EditorCommand,
    ) -> Result<(), EditorError> {
        self.with_session(session, |state| {
            let applied = state.core.execute(origin, command)?;
            self.record_change(state, &applied);
            Ok(())
        })
    }

    fn selection(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<EditorSelection, EditorError> {
        self.with_session(session, |state| state.core.selection(view))
    }

    fn selection_clipboard(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<Option<EditorClipboardContent>, EditorError> {
        self.with_session(session, |state| state.core.selection_clipboard(view))
    }

    fn selection_geometry(
        &self,
        session: SharedEditorSession,
        view: ViewId,
    ) -> Result<Option<SelectionGeometry>, EditorError> {
        self.with_session(session, |state| {
            let selection = state.core.selection(view)?;
            if selection.is_collapsed() {
                return Ok(None);
            }
            let mounted = state
                .views
                .get(&view)
                .ok_or(EditorError::UnknownView { view })?;
            let rectangles = mounted
                .layouts
                .values()
                .flat_map(|cached| cached.geometry.selection_rectangles(selection))
                .map(Into::into)
                .collect::<Vec<_>>();
            Ok((!rectangles.is_empty()).then(|| SelectionGeometry::new(selection, rectangles)))
        })
    }

    fn set_style_catalog(
        &self,
        session: SharedEditorSession,
        styles: StyleCatalogProjection,
    ) -> Result<(), EditorError> {
        self.with_session(session, |state| {
            state.core.set_style_catalog(styles);
            let primary = state.core.primary_block();
            let revision = state.core.revision();
            let projection = state.projections.get(&revision).ok_or_else(|| {
                invalid("current editor projection is unavailable from the retained budget")
            })?;
            for mounted in state.views.values_mut() {
                for (block, cached) in &mut mounted.layouts {
                    if *block == primary {
                        cached
                            .input
                            .update_semantic(projection.semantic(), state.core.style_catalog());
                    }
                    cached.geometry = layout_block(
                        &cached.input,
                        mounted.presentation,
                        self.config.layout_metrics,
                        Some(&cached.geometry),
                    )?;
                }
            }
            Ok(())
        })
    }

    fn set_search_decorations(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        decorations: Vec<SearchDecoration>,
    ) -> Result<(), EditorError> {
        self.with_session(session, |state| {
            state
                .views
                .get_mut(&view)
                .ok_or(EditorError::UnknownView { view })?
                .search = decorations;
            Ok(())
        })
    }

    fn set_spellcheck_decorations(
        &self,
        session: SharedEditorSession,
        view: ViewId,
        decorations: Vec<SpellcheckDecoration>,
    ) -> Result<(), EditorError> {
        self.with_session(session, |state| {
            state
                .views
                .get_mut(&view)
                .ok_or(EditorError::UnknownView { view })?
                .spellcheck = decorations;
            Ok(())
        })
    }

    fn apply_composite_project_edit(
        &self,
        session: SharedEditorSession,
        _operation: ProjectDocumentOperation,
    ) -> Result<(), EditorError> {
        self.with_session(session, |_| {
            Err(invalid(
                "composite project edits are not available in the Iced adapter",
            ))
        })
    }

    fn project(
        &self,
        session: SharedEditorSession,
        through: EditorRevision,
    ) -> AsyncResult<Result<CanonicalProjection, EditorError>> {
        let projection = self.with_session(session, |state| {
            state.projections.get(&through).cloned().ok_or_else(|| {
                invalid("requested projection revision is outside the retained budget")
            })
        });
        Box::pin(async move { projection.map(|prepared| prepared.canonical()) })
    }

    fn events(&self, session: SharedEditorSession) -> EventStream<EditorEvent> {
        let (sender, receiver) = mpsc::channel();
        if let Ok(mut runtime) = self.runtime.lock() {
            match runtime.session_mut(&session) {
                Ok(state) => state.subscribers.push(sender),
                Err(EditorError::Closed) => {
                    let _ = sender.send(EditorEvent::Closed);
                }
                Err(_) => (),
            }
        }
        EventStream::from_receiver(receiver)
    }

    fn close(&self, session: SharedEditorSession) -> AsyncResult<()> {
        if let Ok(mut runtime) = self.runtime.lock()
            && let Some(mut state) = runtime.sessions.remove(&session)
        {
            state.publish(EditorEvent::Closed);
            for mounted in state.views.values() {
                if let Some(record) = runtime.hosts.get_mut(&mounted.host) {
                    record.mounted = false;
                }
            }
        }
        Box::pin(async {})
    }

    fn capabilities(&self) -> EditorCapabilities {
        EditorCapabilities::default()
    }
}

fn layout_block(
    input: &VisibleEditorBlock,
    presentation: MountedViewPresentation,
    metrics: EditorLayoutMetrics,
    previous: Option<&BlockLayoutGeometry>,
) -> Result<BlockLayoutGeometry, EditorError> {
    let mut metrics = metrics;
    // Keep prose usable in split panes without changing document typography.
    metrics.inset_x = metrics
        .inset_x
        .min((presentation.viewport.width * 0.06).max(16.0));
    BlockLayoutGeometry::build(
        input,
        presentation.viewport,
        presentation.pixel_scroll_y,
        metrics,
        previous,
    )
    .map_err(invalid)
}

fn relayout_all(
    mounted: &mut MountedView,
    metrics: EditorLayoutMetrics,
) -> Result<(), EditorError> {
    for cached in mounted.layouts.values_mut() {
        cached.geometry = layout_block(
            &cached.input,
            mounted.presentation,
            metrics,
            Some(&cached.geometry),
        )?;
    }
    Ok(())
}

fn normalized_plain_text_exceeds_limit(text: &str, max_scalars: usize) -> bool {
    let mut characters = text.chars().peekable();
    let mut normalized_scalars = 0usize;
    while let Some(character) = characters.next() {
        if character == '\r' && characters.peek() == Some(&'\n') {
            characters.next();
        }
        normalized_scalars += 1;
        if normalized_scalars > max_scalars {
            return true;
        }
    }
    false
}

fn paste_mark(kind: &PasteMarkKind) -> SemanticInlineMark {
    match kind {
        PasteMarkKind::Bold => SemanticInlineMark::Bold,
        PasteMarkKind::Italic => SemanticInlineMark::Italic,
        PasteMarkKind::Underline => SemanticInlineMark::Underline,
        PasteMarkKind::Strikethrough => SemanticInlineMark::Strikethrough,
        PasteMarkKind::Link(target) => SemanticInlineMark::Link(target.clone()),
        PasteMarkKind::FontFamily(family) => SemanticInlineMark::FontFamily(*family),
        PasteMarkKind::FontSize(size) => SemanticInlineMark::FontSize(*size),
    }
}

const fn startup(reason: &'static str) -> EditorStartupError {
    EditorStartupError { reason }
}

const fn invalid(reason: &'static str) -> EditorError {
    EditorError::InvalidCommand { reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::executor::block_on;
    use parchmint_editor_api::DocumentId;

    #[test]
    fn rich_clipboard_limits_reject_oversized_input_and_keep_normal_markup() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            resource_limits: EditorResourceLimits {
                max_clipboard_scalars: 8,
                max_clipboard_html_bytes: 16,
                max_clipboard_html_tags: 2,
                ..EditorResourceLimits::default()
            },
            ..EditorIcedConfig::default()
        })
        .unwrap();

        let oversized = UntrustedClipboardContent::empty().with_html("<strong>x</strong>");
        assert!(matches!(
            adapter.sanitize_clipboard(&oversized, ClipboardPasteFormat::RichText),
            Err(EditorError::InvalidCommand {
                reason: "raw clipboard HTML exceeds the editor byte limit"
            })
        ));

        let too_many_tags = UntrustedClipboardContent::empty().with_html("<b><i>x</i></b>");
        assert!(matches!(
            adapter.sanitize_clipboard(&too_many_tags, ClipboardPasteFormat::RichText),
            Err(EditorError::InvalidCommand {
                reason: "raw clipboard HTML exceeds the editor tag limit"
            })
        ));

        let normal = UntrustedClipboardContent::empty().with_html("<b>x</b>");
        let paste = adapter
            .sanitize_clipboard(&normal, ClipboardPasteFormat::RichText)
            .unwrap();
        assert_eq!(paste.text(), "x");
        assert_eq!(
            paste.marks(),
            &[parchmint_editor_core::paste::PasteMark {
                range: EditorSelection::new(0.into(), 1.into()),
                kind: PasteMarkKind::Bold,
            }]
        );
        assert!(!paste.unsafe_content_removed());
    }

    #[test]
    fn text_attachment_validation_requires_its_original_live_session() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig::default()).unwrap();
        let document = DocumentId::from_bytes([81; 16]);
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(document, "<p>amber beacon</p>"))
            .unwrap();
        let range = EditorSelection::new(0.into(), 12.into());
        assert_eq!(
            adapter.validate_text_attachment(session.clone(), 0.into(), range, "amber beacon"),
            Ok((0.into(), range))
        );
        block_on(adapter.close(session.clone()));
        let reopened = adapter
            .open_session(CanonicalDocumentLoad::new(document, "<p>amber beacon</p>"))
            .unwrap();
        assert_ne!(session, reopened);
        assert!(matches!(
            adapter.validate_text_attachment(session, 0.into(), range, "amber beacon"),
            Err(EditorError::Closed)
        ));
    }

    #[test]
    fn closing_sessions_releases_documents_and_preserves_closed_capabilities() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            resource_limits: EditorResourceLimits {
                max_sessions: 1,
                ..EditorResourceLimits::default()
            },
            ..EditorIcedConfig::default()
        })
        .unwrap();
        let view = ViewId::from_bytes([1; 16]);
        let host = adapter
            .create_view_host(WindowCapability::new(1, 1), view)
            .unwrap();
        for _ in 0..16 {
            let session = adapter
                .open_session(CanonicalDocumentLoad::new(
                    DocumentId::from_bytes([1; 16]),
                    "chapter ".repeat(20_000),
                ))
                .unwrap();
            adapter.attach_view(session.clone(), view, host).unwrap();
            adapter
                .input_en_us(session.clone(), view, "new text")
                .unwrap();
            let captured = adapter.project(session.clone(), 1.into());
            let mut events = adapter.events(session.clone());
            block_on(adapter.close(session.clone()));
            assert_eq!(events.next(), Some(EditorEvent::Closed));
            assert_eq!(events.next(), None);
            assert!(
                adapter.lock().unwrap().sessions.is_empty(),
                "closed documents must be released"
            );
            assert!(block_on(captured).unwrap().body().starts_with("new text"));
            assert!(matches!(
                adapter.revision(session.clone()),
                Err(EditorError::Closed)
            ));
            assert!(matches!(
                adapter.active_inline_marks(session.clone(), view),
                Err(EditorError::Closed)
            ));
            assert!(matches!(
                adapter.detach_view(session.clone(), view),
                Err(EditorError::Closed)
            ));
            assert!(matches!(
                adapter.attach_view(session.clone(), view, host),
                Err(EditorError::Closed)
            ));
            assert!(matches!(
                block_on(adapter.project(session.clone(), 0.into())),
                Err(EditorError::Closed)
            ));
            let mut late_events = adapter.events(session.clone());
            assert_eq!(late_events.next(), Some(EditorEvent::Closed));
            assert_eq!(late_events.next(), None);
            block_on(adapter.close(session));
        }
        for token in [0, 100] {
            let unknown = SharedEditorSession::new(token);
            block_on(adapter.close(unknown.clone()));
            assert!(matches!(
                adapter.revision(unknown.clone()),
                Err(EditorError::UnknownSession)
            ));
            assert_eq!(adapter.events(unknown).next(), None);
        }
    }
}
