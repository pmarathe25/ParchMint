use iced::keyboard;
use iced::mouse;
use iced::widget::canvas::{self, Action, Canvas, Frame, Path, Text};
use iced::{Color, Element, Length, Point, Rectangle, Renderer, Size, Theme};
use parchmint_editor_api::{
    AtomicBlockKind, BlockFormatKind, BlockId, CommentDecoration, DocumentPosition, EditorAdapter,
    EditorCommand, EditorCommandKind, EditorCommandOrigin, EditorError, EditorRevision,
    EditorSelection, InlineMarkKind, ListDepthChange, SharedEditorSession, SpellcheckDecoration,
    StyleId, ViewId,
};
use std::{
    cell::RefCell,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::adapter::EditorIcedAdapter;
use crate::layout::{
    BlockLayoutGeometry, EditorFontFamily, EditorRectangle, EditorScalarGeometry, EditorViewport,
};

/// An sRGB surface color owned by the ParchMint editor boundary.
///
/// Iced conversion is intentionally private so callers supply semantic colors
/// without taking a dependency on the renderer's color type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorSurfaceColor {
    red: u8,
    green: u8,
    blue: u8,
    alpha: u8,
}

impl EditorSurfaceColor {
    pub const fn rgb(red: u8, green: u8, blue: u8) -> Self {
        Self::rgba(red, green, blue, u8::MAX)
    }

    pub const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    pub const fn red(self) -> u8 {
        self.red
    }

    pub const fn green(self) -> u8 {
        self.green
    }

    pub const fn blue(self) -> u8 {
        self.blue
    }

    pub const fn alpha(self) -> u8 {
        self.alpha
    }

    fn iced(self) -> Color {
        Color::from_rgba8(
            self.red,
            self.green,
            self.blue,
            f32::from(self.alpha) / 255.0,
        )
    }
}

/// Semantic colors for the manuscript canvas and its editable prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorSurfaceTheme {
    manuscript: EditorSurfaceColor,
    text: EditorSurfaceColor,
    selection: EditorSurfaceColor,
    caret: EditorSurfaceColor,
    link: EditorSurfaceColor,
    spellcheck: EditorSurfaceColor,
    comment: EditorSurfaceColor,
}

impl EditorSurfaceTheme {
    pub const fn new(
        manuscript: EditorSurfaceColor,
        text: EditorSurfaceColor,
        selection: EditorSurfaceColor,
        caret: EditorSurfaceColor,
    ) -> Self {
        Self {
            manuscript,
            text,
            selection,
            caret,
            link: caret,
            spellcheck: EditorSurfaceColor::rgb(190, 62, 54),
            comment: EditorSurfaceColor::rgba(191, 137, 31, 96),
        }
    }

    /// The established ParchMint light manuscript palette.
    pub const fn light() -> Self {
        Self::new(
            EditorSurfaceColor::rgb(252, 251, 247),
            EditorSurfaceColor::rgb(37, 42, 39),
            EditorSurfaceColor::rgba(73, 162, 128, 71),
            EditorSurfaceColor::rgb(44, 126, 94),
        )
    }

    /// A fully dark ParchMint manuscript palette; no light prose sheet remains.
    pub const fn dark() -> Self {
        Self::new(
            EditorSurfaceColor::rgb(29, 32, 30),
            EditorSurfaceColor::rgb(232, 235, 230),
            EditorSurfaceColor::rgba(115, 202, 164, 96),
            EditorSurfaceColor::rgb(142, 223, 184),
        )
    }

    pub const fn manuscript(self) -> EditorSurfaceColor {
        self.manuscript
    }

    pub const fn text(self) -> EditorSurfaceColor {
        self.text
    }

    pub const fn selection(self) -> EditorSurfaceColor {
        self.selection
    }

    pub const fn caret(self) -> EditorSurfaceColor {
        self.caret
    }

    pub const fn link(self) -> EditorSurfaceColor {
        self.link
    }

    /// The semantic spelling-warning underline, selected for legibility on
    /// both manuscript palettes.
    pub const fn spellcheck(self) -> EditorSurfaceColor {
        self.spellcheck
    }

    pub const fn comment(self) -> EditorSurfaceColor {
        self.comment
    }
}

impl Default for EditorSurfaceTheme {
    fn default() -> Self {
        Self::light()
    }
}

/// A keyboard action supported by the mounted manuscript surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountedEditorKeyCommand {
    Backspace,
    Delete,
    MoveLeft { extend: bool },
    MoveRight { extend: bool },
    MoveUp { extend: bool },
    MoveDown { extend: bool },
    MoveLineStart { extend: bool },
    MoveLineEnd { extend: bool },
    SelectAll,
    SplitBlock,
    InsertSoftBreak,
    IndentList,
    OutdentList,
}

/// Clipboard operation requested by a focused mounted editor. Platform I/O is
/// deliberately left to the native window that owns the live capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountedEditorClipboardIntent {
    Copy,
    Cut,
    Paste,
    PasteWithoutFormatting,
}

/// A ParchMint-owned interaction emitted by a mounted editor surface.
#[derive(Debug, Clone, PartialEq)]
pub enum MountedEditorMessage {
    Focus(DocumentPosition),
    /// A pointer interaction moved keyboard ownership to another control.
    Blur,
    SetSelection(EditorSelection),
    Scroll {
        delta_y: f32,
        viewport: EditorViewport,
    },
    ViewportChanged(EditorViewport),
    InsertText(String),
    KeyCommand(MountedEditorKeyCommand),
    Clipboard(MountedEditorClipboardIntent),
    ToggleInlineMark(InlineMarkKind),
    SetLink(Option<String>),
    OpenLink(String),
    ToggleBlockFormat(BlockFormatKind),
    InsertAtomicBlock(AtomicBlockKind),
    ApplyParagraphStyle(StyleId),
    /// The pointer entered or left a text-attached comment. This is
    /// presentation-only: the project surface owns the accompanying card,
    /// which remains anchored to the highlighted text rather than the cursor.
    HoverComment {
        link_target: Option<String>,
        comment_id: Option<String>,
        anchor_bounds: (f32, f32, f32, f32),
    },
    /// A secondary-button hit with independent comment and spelling targets.
    OpenSpellingMenu {
        comment_range: EditorSelection,
        spelling_range: Option<EditorSelection>,
        link_target: Option<String>,
        invocation_point: (f32, f32),
    },
}

/// The session-local identity and semantic appearance of one mounted surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedEditorConfig {
    session: SharedEditorSession,
    view: ViewId,
    block: BlockId,
    theme: EditorSurfaceTheme,
}

impl MountedEditorConfig {
    pub const fn new(
        session: SharedEditorSession,
        view: ViewId,
        block: BlockId,
        theme: EditorSurfaceTheme,
    ) -> Self {
        Self {
            session,
            view,
            block,
            theme,
        }
    }

    pub fn session(&self) -> SharedEditorSession {
        self.session.clone()
    }

    pub const fn view(&self) -> ViewId {
        self.view
    }

    pub const fn block(&self) -> BlockId {
        self.block
    }

    pub const fn theme(&self) -> EditorSurfaceTheme {
        self.theme
    }
}

/// The result of routing one editor interaction through the shared session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountedEditorUpdate {
    revision: EditorRevision,
    document_changed: bool,
    active_style: StyleId,
}

impl MountedEditorUpdate {
    pub const fn revision(self) -> EditorRevision {
        self.revision
    }

    pub const fn document_changed(self) -> bool {
        self.document_changed
    }

    pub const fn active_style(self) -> StyleId {
        self.active_style
    }
}

#[derive(Clone)]
struct EditorSurface {
    content: Arc<Mutex<SurfaceContent>>,
    paint_background: bool,
}

#[derive(Clone)]
struct SurfaceContent {
    geometry: BlockLayoutGeometry,
    selection: EditorSelection,
    focused: bool,
    viewport: EditorViewport,
    theme: EditorSurfaceTheme,
    spellcheck: Vec<SpellcheckDecoration>,
    comments: Vec<CommentDecoration>,
}

struct SurfaceState {
    drawing: RefCell<SurfaceDrawingCache>,
    focused: bool,
    modifiers: keyboard::Modifiers,
    drag_anchor: Option<DocumentPosition>,
    upstream_caret: Option<DocumentPosition>,
    last_click: Option<SurfaceClick>,
    hovered_comment: Option<String>,
    hovered_link: Option<String>,
    caret_visible: bool,
    next_caret_blink: Option<Instant>,
    pending_scroll_y: f32,
    scroll_inertia_y: f32,
    last_wheel: Option<Instant>,
    last_wheel_delta: f32,
    last_scroll_step: Option<Instant>,
}

struct SurfaceDrawingCache {
    theme: Option<EditorSurfaceTheme>,
    background: canvas::Cache,
    line_group: canvas::Group,
    scalars: Arc<[EditorScalarGeometry]>,
    lines: Vec<(Range<usize>, canvas::Cache)>,
    #[cfg(test)]
    repaint_counts: Vec<u64>,
}

impl Default for SurfaceDrawingCache {
    fn default() -> Self {
        Self {
            theme: None,
            background: canvas::Cache::new(),
            // Keep independent line invalidation while sharing the GPU glyph atlas.
            line_group: canvas::Group::unique(),
            scalars: Arc::default(),
            lines: Vec::new(),
            #[cfg(test)]
            repaint_counts: Vec::new(),
        }
    }
}

impl SurfaceDrawingCache {
    fn draw(
        &mut self,
        renderer: &Renderer,
        size: Size,
        content: &SurfaceContent,
        paint_background: bool,
    ) -> (Option<canvas::Geometry>, Vec<canvas::Geometry>) {
        if self.theme != Some(content.theme) {
            self.background.clear();
            for (_, cache) in &self.lines {
                cache.clear();
            }
            self.theme = Some(content.theme);
        }
        let background = paint_background.then(|| {
            self.background.draw(renderer, size, |frame| {
                frame.fill(
                    &Path::rectangle(Point::ORIGIN, size),
                    content.theme.manuscript().iced(),
                );
            })
        });
        let scalars = content.geometry.shared_draw_scalars();
        let mut geometry = Vec::new();
        let mut start = 0;
        while start < scalars.len() {
            let end = start
                + scalars[start..]
                    .iter()
                    .take_while(|scalar| scalar.bounds.y == scalars[start].bounds.y)
                    .count();
            let index = geometry.len();
            if index == self.lines.len() {
                self.lines
                    .push((0..0, canvas::Cache::with_group(self.line_group)));
                #[cfg(test)]
                self.repaint_counts.push(0);
            }
            let (previous, cache) = &mut self.lines[index];
            if !same_paint(&self.scalars[previous.clone()], &scalars[start..end]) {
                cache.clear();
            }
            #[cfg(test)]
            let mut repainted = false;
            geometry.push(cache.draw(renderer, size, |frame| {
                #[cfg(test)]
                {
                    repainted = true;
                }
                for scalar in &scalars[start..end] {
                    draw_scalar_text(frame, scalar, content.theme);
                }
            }));
            #[cfg(test)]
            if repainted {
                self.repaint_counts[index] += 1;
            }
            *previous = start..end;
            start = end;
        }
        self.lines.truncate(geometry.len());
        #[cfg(test)]
        self.repaint_counts.truncate(geometry.len());
        self.scalars = scalars;
        (background, geometry)
    }
}

fn same_paint(previous: &[EditorScalarGeometry], current: &[EditorScalarGeometry]) -> bool {
    std::ptr::eq(previous, current)
        || (previous.len() == current.len()
            && previous.iter().zip(current).all(|(old, new)| {
                // Inserting in an earlier paragraph shifts document positions without
                // changing these pixels. Hit testing still uses the current geometry.
                EditorScalarGeometry {
                    position: new.position,
                    ..*old
                } == *new
            }))
}

#[derive(Clone, Copy)]
struct SurfaceClick {
    position: Point,
    at: Instant,
    count: u8,
}

impl Default for SurfaceState {
    fn default() -> Self {
        Self {
            drawing: RefCell::default(),
            focused: false,
            modifiers: keyboard::Modifiers::NONE,
            drag_anchor: None,
            upstream_caret: None,
            last_click: None,
            hovered_comment: None,
            hovered_link: None,
            caret_visible: true,
            next_caret_blink: None,
            pending_scroll_y: 0.0,
            scroll_inertia_y: 0.0,
            last_wheel: None,
            last_wheel_delta: 0.0,
            last_scroll_step: None,
        }
    }
}

impl SurfaceState {
    const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
    const MULTI_CLICK_DISTANCE_SQUARED: f32 = 64.0;
    const MOMENTUM_DECAY: f32 = 0.92;
    const MOMENTUM_LIMIT: f32 = 480.0;

    fn add_scroll_inertia(&mut self, delta: f32, now: Instant) {
        // Symmetric in both directions, matching the scrollable smoothing:
        // a fresh (zero) prior never counts as continuing.
        let continuing = self.last_wheel.is_some_and(|previous| {
            now.saturating_duration_since(previous) <= Duration::from_millis(180)
        }) && self.last_wheel_delta != 0.0
            && delta != 0.0
            && self.last_wheel_delta.signum() == delta.signum();
        self.scroll_inertia_y = if continuing {
            (self.scroll_inertia_y * 0.70 + delta * 0.35)
                .clamp(-Self::MOMENTUM_LIMIT, Self::MOMENTUM_LIMIT)
        } else {
            (delta * 0.25).clamp(-Self::MOMENTUM_LIMIT, Self::MOMENTUM_LIMIT)
        };
        self.last_wheel = Some(now);
        self.last_wheel_delta = delta;
    }

    fn wheel(&mut self, delta: f32, now: Instant) {
        if self.pending_scroll_y * delta < 0.0 {
            self.pending_scroll_y = 0.0;
        }
        self.add_scroll_inertia(delta, now);
        self.pending_scroll_y += delta;
    }

    fn pixel_wheel(&mut self, delta: f32, now: Instant) {
        self.pending_scroll_y = 0.0;
        self.add_scroll_inertia(delta, now);
    }

    fn clear_scroll(&mut self) {
        self.pending_scroll_y = 0.0;
        self.scroll_inertia_y = 0.0;
        self.last_wheel = None;
        self.last_wheel_delta = 0.0;
        self.last_scroll_step = None;
    }

    fn scroll_active(&self) -> bool {
        self.pending_scroll_y.abs() > f32::EPSILON || self.scroll_inertia_y.abs() > f32::EPSILON
    }

    fn next_scroll_step(&mut self, now: Instant) -> f32 {
        let frames = self
            .last_scroll_step
            .replace(now)
            .map_or(1.0, |previous| {
                now.saturating_duration_since(previous).as_secs_f32() / 0.016
            })
            .clamp(0.0, 4.0);
        let step = if self.pending_scroll_y.abs() < 1.0 {
            self.pending_scroll_y
        } else {
            self.pending_scroll_y * (1.0 - 0.58_f32.powf(frames))
        };
        self.pending_scroll_y -= step;
        let inertia = if self.last_wheel.is_some_and(|previous| {
            now.saturating_duration_since(previous) >= Duration::from_millis(32)
        }) {
            let decay = Self::MOMENTUM_DECAY.powf(frames);
            let velocity = self.scroll_inertia_y * (1.0 - decay) / (1.0 - Self::MOMENTUM_DECAY);
            self.scroll_inertia_y *= decay;
            if self.scroll_inertia_y.abs() < 0.3 {
                self.scroll_inertia_y = 0.0;
            }
            velocity
        } else {
            0.0
        };
        step + inertia
    }

    fn register_left_click(&mut self, position: Point) -> u8 {
        let now = Instant::now();
        let count = self
            .last_click
            .filter(|prior| {
                now.saturating_duration_since(prior.at) <= Self::MULTI_CLICK_INTERVAL
                    && (prior.position.x - position.x).powi(2)
                        + (prior.position.y - position.y).powi(2)
                        <= Self::MULTI_CLICK_DISTANCE_SQUARED
            })
            .map_or(1, |prior| prior.count.saturating_add(1));
        if count >= 3 {
            self.last_click = None;
            3
        } else {
            self.last_click = Some(SurfaceClick {
                position,
                at: now,
                count,
            });
            count
        }
    }
}

impl canvas::Program<MountedEditorMessage> for EditorSurface {
    type State = SurfaceState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<MountedEditorMessage>> {
        let mut content = self.content();
        let became_focused = content.focused && !state.focused;
        state.focused = content.focused;
        if !content.focused
            || !content.selection.is_collapsed()
            || became_focused
            || matches!(
                event,
                iced::Event::Keyboard(keyboard::Event::KeyPressed { .. })
                    | iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            )
        {
            state.caret_visible = true;
            state.next_caret_blink = None;
        }
        if matches!(
            event,
            iced::Event::Keyboard(keyboard::Event::KeyPressed { .. })
                | iced::Event::Mouse(mouse::Event::ButtonPressed(_))
                | iced::Event::Window(iced::window::Event::Unfocused)
        ) {
            state.clear_scroll();
        }
        if let iced::Event::Window(iced::window::Event::RedrawRequested(now)) = event
            && state.scroll_active()
        {
            return Some(Action::publish(MountedEditorMessage::Scroll {
                delta_y: state.next_scroll_step(*now),
                viewport: viewport_from_bounds(bounds)?,
            }));
        }
        if let iced::Event::Window(iced::window::Event::RedrawRequested(now)) = event
            && content.focused
            && content.selection.is_collapsed()
        {
            let next = state
                .next_caret_blink
                .get_or_insert(*now + Duration::from_millis(530));
            if *now >= *next {
                state.caret_visible = !state.caret_visible;
                *next = *now + Duration::from_millis(530);
            }
            return Some(Action::request_redraw_at(*next));
        }
        if matches!(
            event,
            iced::Event::Keyboard(keyboard::Event::KeyPressed { .. })
        ) {
            state.upstream_caret = None;
        }
        match event {
            iced::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
                None
            }
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let Some(position) = cursor.position_in(bounds) else {
                    if state.focused {
                        state.focused = false;
                        state.drag_anchor = None;
                        content.focused = false;
                        return Some(Action::publish(MountedEditorMessage::Blur));
                    }
                    return None;
                };
                if state.modifiers.command()
                    && let Some(url) = content.geometry.link_at(position.x, position.y)
                {
                    state.drag_anchor = None;
                    return Some(
                        Action::publish(MountedEditorMessage::OpenLink(url.to_owned()))
                            .and_capture(),
                    );
                }
                let (document, caret) = content.geometry.hit_test_caret(position.x, position.y)?;
                state.upstream_caret = content
                    .geometry
                    .caret(document)
                    .filter(|normal| caret.y < normal.y)
                    .map(|_| document);
                state.focused = true;
                content.focused = true;
                let clicks = state.register_left_click(position);
                let extend = state.modifiers.contains(keyboard::Modifiers::SHIFT);
                let anchor = if extend {
                    content.selection.anchor()
                } else {
                    document
                };
                let message = if clicks == 3 {
                    state.drag_anchor = None;
                    MountedEditorMessage::SetSelection(
                        content
                            .geometry
                            .paragraph_selection_at(document)
                            .unwrap_or_else(|| EditorSelection::new(document, document)),
                    )
                } else if clicks == 2 {
                    state.drag_anchor = None;
                    MountedEditorMessage::SetSelection(
                        content
                            .geometry
                            .word_selection_at(document)
                            .unwrap_or_else(|| EditorSelection::new(document, document)),
                    )
                } else if extend {
                    state.drag_anchor = Some(anchor);
                    MountedEditorMessage::SetSelection(EditorSelection::new(anchor, document))
                } else {
                    state.drag_anchor = Some(anchor);
                    MountedEditorMessage::Focus(document)
                };
                Some(Action::publish(message).and_capture())
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.drag_anchor.is_some() => {
                let position = cursor.position_in(bounds)?;
                let (document, caret) = content.geometry.hit_test_caret(position.x, position.y)?;
                state.upstream_caret = content
                    .geometry
                    .caret(document)
                    .filter(|normal| caret.y < normal.y)
                    .map(|_| document);
                Some(
                    Action::publish(MountedEditorMessage::SetSelection(EditorSelection::new(
                        state.drag_anchor.expect("drag anchor guard"),
                        document,
                    )))
                    .and_capture(),
                )
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let link = cursor
                    .position_in(bounds)
                    .and_then(|p| content.geometry.link_at(p.x, p.y))
                    .map(str::to_owned);
                let link_changed = state.hovered_link != link;
                state.hovered_link = link;
                let (comment_id, anchor_bounds) = cursor
                    .position_in(bounds)
                    .map(|position| {
                        comment_hit(&content, position.x, position.y)
                            .unwrap_or((None, (0.0, 0.0, 0.0, 0.0)))
                    })
                    .unwrap_or((None, (0.0, 0.0, 0.0, 0.0)));
                if state.hovered_comment == comment_id && !link_changed {
                    return None;
                }
                state.hovered_comment = comment_id.clone();
                Some(Action::publish(MountedEditorMessage::HoverComment {
                    link_target: state.hovered_link.clone(),
                    comment_id,
                    anchor_bounds,
                }))
            }
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if state.drag_anchor.take().is_some() =>
            {
                Some(Action::capture())
            }
            iced::Event::Mouse(mouse::Event::WheelScrolled { delta }) if cursor.is_over(bounds) => {
                let now = Instant::now();
                let delta_y = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => {
                        state.wheel(-*y * 60.0, now);
                        state.next_scroll_step(now)
                    }
                    mouse::ScrollDelta::Pixels { y, .. } => {
                        state.pixel_wheel(-*y, now);
                        -*y
                    }
                };
                Some(
                    Action::publish(MountedEditorMessage::Scroll {
                        delta_y,
                        viewport: viewport_from_bounds(bounds)?,
                    })
                    .and_capture(),
                )
            }
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => {
                let position = cursor.position_in(bounds)?;
                let comment_range = comment_range_at(&content, position.x, position.y)?;
                Some(
                    Action::publish(MountedEditorMessage::OpenSpellingMenu {
                        comment_range,
                        spelling_range: spelling_range_at(&content, position.x, position.y),
                        link_target: content
                            .geometry
                            .link_at(position.x, position.y)
                            .map(str::to_owned),
                        invocation_point: (position.x, position.y),
                    })
                    .and_capture(),
                )
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if state.focused && clipboard_shortcut(key.as_ref(), *modifiers).is_some() =>
            {
                Some(
                    Action::publish(MountedEditorMessage::Clipboard(
                        clipboard_shortcut(key.as_ref(), *modifiers)
                            .expect("guard resolved a clipboard shortcut"),
                    ))
                    .and_capture(),
                )
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if state.focused && formatting_shortcut(key.as_ref(), *modifiers).is_some() =>
            {
                Some(
                    Action::publish(MountedEditorMessage::ToggleInlineMark(
                        formatting_shortcut(key.as_ref(), *modifiers)
                            .expect("guard resolved a formatting shortcut"),
                    ))
                    .and_capture(),
                )
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if state.focused && mounted_key_command(key.as_ref(), *modifiers).is_some() =>
            {
                let command = mounted_key_command(key.as_ref(), *modifiers)
                    .expect("guard resolved a mounted key command");
                Some(Action::publish(MountedEditorMessage::KeyCommand(command)).and_capture())
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                text: Some(text),
                modifiers,
                ..
            }) if state.focused && is_text_input(text, *modifiers) => Some(
                Action::publish(MountedEditorMessage::InsertText(text.to_string())).and_capture(),
            ),
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let content = self.content();
        let (background, text) = state.drawing.borrow_mut().draw(
            renderer,
            bounds.size(),
            &content,
            self.paint_background,
        );
        let mut frame = Frame::new(renderer, bounds.size());

        frame.with_clip(canvas_clip_bounds(bounds), |frame| {
            let range = content.geometry.document_range();
            if range.start().value() == 0
                && range.end().value() == 0
                && let Some(caret) = content.geometry.caret(range.start())
            {
                let mut color = content.theme.text().iced();
                color.a = 0.55;
                frame.fill_text(Text {
                    content: "Start writing…".to_owned(),
                    position: Point::new(caret.x + 3.0, caret.y),
                    color,
                    size: iced::Pixels::from(16.0),
                    font: iced::Font::with_name("Source Serif 4"),
                    ..Text::default()
                });
            }
            for selection in content.geometry.selection_rectangles(content.selection) {
                fill_rectangle(frame, selection, content.theme.selection().iced());
            }

            for scalar in content.geometry.draw_scalars() {
                // Tabs have already contributed their semantic advance to the
                // shared geometry. Painting their control code asks the font
                // fallback for a missing-glyph box, so leave the tab blank
                // while preserving its caret and hit-test position.
                if scalar.character == '\n' || scalar.character == '\t' {
                    continue;
                }
                if let Some(kind) = scalar.atomic {
                    if kind == AtomicBlockKind::PageBreak {
                        draw_atomic_block(frame, scalar, kind, content.theme);
                    }
                    continue;
                }
                if scalar.underline || scalar.link {
                    fill_rectangle(
                        frame,
                        EditorRectangle {
                            x: scalar.bounds.x,
                            y: scalar.bounds.y + scalar.bounds.height - 2.0,
                            width: scalar.bounds.width,
                            height: 1.0,
                        },
                        if scalar.link {
                            content.theme.link().iced()
                        } else {
                            content.theme.text().iced()
                        },
                    );
                }
                if scalar.strikethrough {
                    fill_rectangle(
                        frame,
                        EditorRectangle {
                            x: scalar.bounds.x,
                            y: scalar.bounds.y + scalar.bounds.height * 0.5,
                            width: scalar.bounds.width,
                            height: 1.0,
                        },
                        content.theme.text().iced(),
                    );
                }
            }

            for decoration in &content.spellcheck {
                for rectangle in content.geometry.selection_rectangles(decoration.range()) {
                    fill_rectangle(
                        frame,
                        EditorRectangle {
                            x: rectangle.x,
                            y: rectangle.y + rectangle.height - 1.0,
                            width: rectangle.width,
                            height: 2.0,
                        },
                        content.theme.spellcheck().iced(),
                    );
                }
            }

            for decoration in &content.comments {
                for rectangle in content.geometry.selection_rectangles(decoration.range()) {
                    // Annotated text is always highlighted so notes are
                    // discoverable without hovering. The active thread keeps
                    // the full-strength fill while inactive threads use the
                    // same highlight at a softer alpha.
                    let color = if decoration.active() {
                        content.theme.comment().iced()
                    } else {
                        let mut color = content.theme.comment().iced();
                        color.a *= 0.65;
                        color
                    };
                    fill_rectangle(frame, rectangle, color);
                }
            }

            if self.draws_focused_caret(state, &content)
                && let Some(caret) = content.geometry.caret_with_affinity(
                    content.selection.head(),
                    state.upstream_caret == Some(content.selection.head()),
                )
            {
                fill_rectangle(frame, caret, content.theme.caret().iced());
            }
        });

        let mut geometry = Vec::with_capacity(text.len() + 2);
        geometry.extend(background);
        geometry.push(frame.into_geometry());
        geometry.extend(text);
        geometry
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if cursor.is_over(bounds) {
            mouse::Interaction::Text
        } else {
            mouse::Interaction::default()
        }
    }
}

fn canvas_clip_bounds(bounds: Rectangle) -> Rectangle {
    Rectangle {
        x: 0.0,
        y: 0.0,
        width: bounds.width,
        height: bounds.height,
    }
}

impl EditorSurface {
    fn content(&self) -> MutexGuard<'_, SurfaceContent> {
        self.content.lock().expect("editor surface content lock")
    }

    fn draws_focused_caret(&self, _state: &SurfaceState, content: &SurfaceContent) -> bool {
        content.focused && content.selection.is_collapsed() && _state.caret_visible
    }
}

fn spelling_range_at(content: &SurfaceContent, x: f32, y: f32) -> Option<EditorSelection> {
    if content.spellcheck.is_empty() {
        return None;
    }
    let document = content.geometry.hit_test(x, y)?;
    content
        .spellcheck
        .iter()
        .map(SpellcheckDecoration::range)
        .find(|range| {
            range.start().value() <= document.value() && document.value() < range.end().value()
        })
}

fn comment_range_at(content: &SurfaceContent, x: f32, y: f32) -> Option<EditorSelection> {
    if !content.selection.is_collapsed() {
        // A contextual comment action belongs to the current selection even
        // when the menu is opened from its convenient nearby whitespace.
        // Collapsing it based on the pointer's pixel location creates a
        // surprising cursor comment instead of the selected-text anchor.
        return Some(content.selection);
    }
    let document = content.geometry.hit_test(x, y)?;
    Some(EditorSelection::new(document, document))
}

type CommentAnchorBounds = (f32, f32, f32, f32);
type CommentHit = (Option<String>, CommentAnchorBounds);

#[cfg(test)]
fn comment_at(content: &SurfaceContent, x: f32, y: f32) -> Option<String> {
    comment_hit(content, x, y).and_then(|(comment, _)| comment)
}

fn comment_hit(content: &SurfaceContent, x: f32, y: f32) -> Option<CommentHit> {
    if content.comments.is_empty() {
        return None;
    }
    content.comments.iter().find_map(|decoration| {
        let rectangles = content.geometry.selection_rectangles(decoration.range());
        if !comment_line_contains(&rectangles, x, y) {
            return None;
        }
        // The hover region covers the selected span on one line, or every
        // intervening line for a multiline note. The popover therefore stays
        // open while the pointer travels through surrounding whitespace.
        let (first, last) = (rectangles.first()?, rectangles.last()?);
        let (anchor_x, anchor_width) = if first.y == last.y {
            (first.x, last.x + last.width - first.x)
        } else {
            (0.0, content.viewport.width)
        };
        Some((
            Some(
                decoration
                    .comment()
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            ),
            (
                anchor_x,
                first.y,
                anchor_width,
                last.y + last.height - first.y,
            ),
        ))
    })
}

fn comment_line_contains(rectangles: &[EditorRectangle], x: f32, y: f32) -> bool {
    let (Some(first), Some(last)) = (rectangles.first(), rectangles.last()) else {
        return false;
    };
    if y < first.y || y >= last.y + last.height {
        return false;
    }
    if (first.y - last.y).abs() < f32::EPSILON {
        return x >= first.x && x < last.x + last.width;
    }
    if y < first.y + first.height {
        return x >= first.x;
    }
    if y >= last.y {
        return x < last.x + last.width;
    }
    true
}

fn viewport_from_bounds(bounds: Rectangle) -> Option<EditorViewport> {
    EditorViewport::new(bounds.width, bounds.height).ok()
}

/// A retained handle for refreshing the state observed by an existing Canvas.
#[derive(Clone)]
struct SurfaceHandle {
    content: Arc<Mutex<SurfaceContent>>,
}

impl SurfaceHandle {
    #[cfg(test)]
    fn content(&self) -> SurfaceContent {
        self.content
            .lock()
            .expect("editor surface content lock")
            .clone()
    }

    fn geometry(&self) -> BlockLayoutGeometry {
        self.content
            .lock()
            .expect("editor surface content lock")
            .geometry
            .clone()
    }

    fn is_focused(&self) -> bool {
        self.content
            .lock()
            .expect("editor surface content lock")
            .focused
    }

    fn refresh_from_adapter(
        &self,
        adapter: &EditorIcedAdapter,
        session: SharedEditorSession,
        view: ViewId,
        block: BlockId,
    ) -> Result<(), parchmint_editor_api::EditorError> {
        let presentation = adapter.view_snapshot(session.clone(), view)?.presentation;
        let geometry = adapter.geometry(session.clone(), view, block)?;
        let selection = adapter.selection(session.clone(), view)?;
        let spellcheck = adapter.spellcheck_decorations(session.clone(), view)?;
        let comments = adapter.comment_decorations(session.clone(), view)?;
        let mut content =
            self.content
                .lock()
                .map_err(|_| parchmint_editor_api::EditorError::InvalidCommand {
                    reason: "editor surface content lock is poisoned",
                })?;
        content.geometry = geometry;
        content.selection = selection;
        content.spellcheck = spellcheck;
        content.comments = comments;
        content.focused = presentation.focused;
        content.viewport = presentation.viewport;
        Ok(())
    }

    fn set_theme(&self, theme: EditorSurfaceTheme) {
        self.content
            .lock()
            .expect("editor surface content lock")
            .theme = theme;
    }

    fn element(&self) -> Element<'static, MountedEditorMessage> {
        self.element_with_background(true)
    }

    fn element_with_background(
        &self,
        paint_background: bool,
    ) -> Element<'static, MountedEditorMessage> {
        let viewport = self
            .content
            .lock()
            .expect("editor surface content lock")
            .viewport;
        editor_surface(
            Arc::clone(&self.content),
            Size::new(viewport.width, viewport.height),
            paint_background,
        )
    }
}

fn editor_surface(
    content: Arc<Mutex<SurfaceContent>>,
    _size: Size,
    paint_background: bool,
) -> Element<'static, MountedEditorMessage> {
    Canvas::new(EditorSurface {
        content,
        paint_background,
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn mounted_surface(
    adapter: &EditorIcedAdapter,
    session: SharedEditorSession,
    view: ViewId,
    block: BlockId,
    theme: EditorSurfaceTheme,
) -> Result<SurfaceHandle, EditorError> {
    let presentation = adapter.view_snapshot(session.clone(), view)?.presentation;
    let geometry = adapter.geometry(session.clone(), view, block)?;
    let selection = adapter.selection(session.clone(), view)?;
    let spellcheck = adapter.spellcheck_decorations(session.clone(), view)?;
    let comments = adapter.comment_decorations(session.clone(), view)?;
    let content = Arc::new(Mutex::new(SurfaceContent {
        geometry,
        selection,
        focused: presentation.focused,
        viewport: presentation.viewport,
        theme,
        spellcheck,
        comments,
    }));
    let handle = SurfaceHandle {
        content: Arc::clone(&content),
    };
    Ok(handle)
}

/// Applies messages emitted by the mounted surface through the adapter boundary.
///
/// This is a synthetic/headless event bridge. It deliberately does not access
/// the operating-system clipboard or native compositor.
fn apply_surface_message(
    adapter: &EditorIcedAdapter,
    session: SharedEditorSession,
    view: ViewId,
    surface: Option<&SurfaceHandle>,
    message: MountedEditorMessage,
) -> Result<(), EditorError> {
    match message {
        MountedEditorMessage::Focus(position) => {
            let revision = adapter.revision(session.clone())?;
            adapter.execute(
                session.clone(),
                EditorCommandOrigin::new(view),
                EditorCommand::new(
                    revision,
                    EditorCommandKind::SetSelection {
                        selection: EditorSelection::new(position, position),
                    },
                ),
            )?;
            let snapshot = adapter.view_snapshot(session.clone(), view)?;
            adapter.set_view_presentation(
                session,
                view,
                crate::MountedViewPresentation {
                    focused: true,
                    ..snapshot.presentation
                },
            )
        }
        MountedEditorMessage::Blur => {
            let snapshot = adapter.view_snapshot(session.clone(), view)?;
            adapter.set_view_presentation(
                session,
                view,
                crate::MountedViewPresentation {
                    focused: false,
                    ..snapshot.presentation
                },
            )
        }
        MountedEditorMessage::SetSelection(selection) => {
            set_selection(adapter, session.clone(), view, selection)?;
            let snapshot = adapter.view_snapshot(session.clone(), view)?;
            adapter.set_view_presentation(
                session,
                view,
                crate::MountedViewPresentation {
                    focused: true,
                    ..snapshot.presentation
                },
            )
        }
        MountedEditorMessage::Scroll { delta_y, viewport } => {
            let snapshot = adapter.view_snapshot(session.clone(), view)?;
            let requested = (snapshot.presentation.pixel_scroll_y + delta_y).max(0.0);
            adapter.set_view_presentation(
                session,
                view,
                crate::MountedViewPresentation {
                    pixel_scroll_y: requested,
                    viewport,
                    ..snapshot.presentation
                },
            )
        }
        MountedEditorMessage::ViewportChanged(viewport) => {
            let snapshot = adapter.view_snapshot(session.clone(), view)?;
            adapter.set_view_presentation(
                session,
                view,
                crate::MountedViewPresentation {
                    viewport,
                    ..snapshot.presentation
                },
            )
        }
        MountedEditorMessage::InsertText(text) => adapter.input_en_us(session, view, &text),
        MountedEditorMessage::KeyCommand(command) => {
            let surface = surface.ok_or(EditorError::InvalidCommand {
                reason: "mounted editor key input requires retained surface state",
            })?;
            apply_key_command(adapter, session, view, surface, command)
        }
        MountedEditorMessage::Clipboard(_) => Ok(()),
        MountedEditorMessage::ToggleInlineMark(mark) => {
            let range = adapter.selection(session.clone(), view)?;
            let revision = adapter.revision(session.clone())?;
            adapter.execute(
                session,
                EditorCommandOrigin::new(view),
                EditorCommand::new(
                    revision,
                    EditorCommandKind::ToggleInlineMark { range, mark },
                ),
            )
        }
        MountedEditorMessage::SetLink(target) => {
            let range = adapter.selection(session.clone(), view)?;
            let revision = adapter.revision(session.clone())?;
            adapter.execute(
                session,
                EditorCommandOrigin::new(view),
                EditorCommand::new(revision, EditorCommandKind::SetLink { range, target }),
            )
        }
        MountedEditorMessage::ToggleBlockFormat(format) => {
            let range = adapter.selection(session.clone(), view)?;
            let revision = adapter.revision(session.clone())?;
            adapter.execute(
                session,
                EditorCommandOrigin::new(view),
                EditorCommand::new(
                    revision,
                    EditorCommandKind::ToggleBlockFormat { range, format },
                ),
            )
        }
        MountedEditorMessage::InsertAtomicBlock(kind) => {
            let selection = adapter.selection(session.clone(), view)?;
            let revision = adapter.revision(session.clone())?;
            adapter.execute(
                session,
                EditorCommandOrigin::new(view),
                EditorCommand::new(
                    revision,
                    EditorCommandKind::InsertAtomicBlock {
                        selection: EditorSelection::new(selection.end(), selection.end()),
                        kind,
                    },
                ),
            )
        }
        MountedEditorMessage::ApplyParagraphStyle(style) => {
            let range = adapter.selection(session.clone(), view)?;
            let revision = adapter.revision(session.clone())?;
            adapter.execute(
                session,
                EditorCommandOrigin::new(view),
                EditorCommand::new(
                    revision,
                    EditorCommandKind::ApplyParagraphStyle { range, style },
                ),
            )
        }
        // The native shell owns the popover and validates its exact revision
        // before it executes an action. The canvas has already performed the
        // range hit test before publishing this message.
        MountedEditorMessage::OpenSpellingMenu { .. }
        | MountedEditorMessage::HoverComment { .. }
        | MountedEditorMessage::OpenLink(_) => Ok(()),
    }
}

fn apply_key_command(
    adapter: &EditorIcedAdapter,
    session: SharedEditorSession,
    view: ViewId,
    surface: &SurfaceHandle,
    command: MountedEditorKeyCommand,
) -> Result<(), EditorError> {
    let selection = adapter.selection(session.clone(), view)?;
    let geometry = surface.geometry();
    let head = selection.head();
    let selection_or_adjacent = match command {
        MountedEditorKeyCommand::Backspace => selection
            .is_collapsed()
            .then(|| geometry.previous_caret(head))
            .flatten()
            .map(|previous| EditorSelection::new(previous, head))
            .or((!selection.is_collapsed()).then_some(selection)),
        MountedEditorKeyCommand::Delete => selection
            .is_collapsed()
            .then(|| geometry.next_caret(head))
            .flatten()
            .map(|next| EditorSelection::new(head, next))
            .or((!selection.is_collapsed()).then_some(selection)),
        MountedEditorKeyCommand::MoveLeft { extend } => {
            if !extend && !selection.is_collapsed() {
                Some(EditorSelection::new(selection.start(), selection.start()))
            } else {
                geometry
                    .previous_caret(head)
                    .map(|previous| moved_selection(selection, previous, extend))
            }
        }
        MountedEditorKeyCommand::MoveRight { extend } => {
            if !extend && !selection.is_collapsed() {
                Some(EditorSelection::new(selection.end(), selection.end()))
            } else {
                geometry
                    .next_caret(head)
                    .map(|next| moved_selection(selection, next, extend))
            }
        }
        MountedEditorKeyCommand::MoveUp { extend } => geometry
            .caret_above(head)
            .map(|target| moved_selection(selection, target, extend)),
        MountedEditorKeyCommand::MoveDown { extend } => geometry
            .caret_below(head)
            .map(|target| moved_selection(selection, target, extend)),
        MountedEditorKeyCommand::MoveLineStart { extend } => geometry
            .line_start(head)
            .map(|target| moved_selection(selection, target, extend)),
        MountedEditorKeyCommand::MoveLineEnd { extend } => geometry
            .line_end(head)
            .map(|target| moved_selection(selection, target, extend)),
        MountedEditorKeyCommand::SelectAll => Some(geometry.document_range()),
        MountedEditorKeyCommand::SplitBlock
        | MountedEditorKeyCommand::InsertSoftBreak
        | MountedEditorKeyCommand::IndentList
        | MountedEditorKeyCommand::OutdentList => Some(selection),
    };
    let Some(range) = selection_or_adjacent else {
        return Ok(());
    };
    let revision = adapter.revision(session.clone())?;
    let kind = match command {
        MountedEditorKeyCommand::Backspace | MountedEditorKeyCommand::Delete => {
            EditorCommandKind::DeleteRange { range }
        }
        MountedEditorKeyCommand::MoveLeft { .. }
        | MountedEditorKeyCommand::MoveRight { .. }
        | MountedEditorKeyCommand::MoveUp { .. }
        | MountedEditorKeyCommand::MoveDown { .. }
        | MountedEditorKeyCommand::MoveLineStart { .. }
        | MountedEditorKeyCommand::MoveLineEnd { .. }
        | MountedEditorKeyCommand::SelectAll => {
            EditorCommandKind::SetSelection { selection: range }
        }
        MountedEditorKeyCommand::SplitBlock => EditorCommandKind::SplitBlock { selection: range },
        MountedEditorKeyCommand::InsertSoftBreak => {
            EditorCommandKind::InsertSoftBreak { selection: range }
        }
        MountedEditorKeyCommand::IndentList | MountedEditorKeyCommand::OutdentList => {
            let is_list = matches!(
                geometry.block_kind_at(range.head()),
                Some(
                    parchmint_editor_api::SemanticBlockKind::UnorderedListItem
                        | parchmint_editor_api::SemanticBlockKind::OrderedListItem
                )
            );
            if is_list {
                EditorCommandKind::AdjustListDepth {
                    range,
                    change: if command == MountedEditorKeyCommand::IndentList {
                        ListDepthChange::Indent
                    } else {
                        ListDepthChange::Outdent
                    },
                }
            } else if command == MountedEditorKeyCommand::IndentList {
                EditorCommandKind::ReplaceRange {
                    range,
                    text: "\t".to_owned(),
                }
            } else {
                return Ok(());
            }
        }
    };
    let advance = match &kind {
        EditorCommandKind::ReplaceRange { range, text } => Some(DocumentPosition::from(
            range.start().value() + text.chars().count() as u64,
        )),
        EditorCommandKind::InsertSoftBreak { selection } => {
            Some(DocumentPosition::from(selection.start().value() + 1))
        }
        _ => None,
    };
    adapter.execute(
        session.clone(),
        EditorCommandOrigin::new(view),
        EditorCommand::new(revision, kind),
    )?;
    if let Some(caret) = advance {
        set_selection(
            adapter,
            session.clone(),
            view,
            EditorSelection::new(caret, caret),
        )?;
    }
    if !matches!(
        command,
        MountedEditorKeyCommand::Backspace
            | MountedEditorKeyCommand::Delete
            | MountedEditorKeyCommand::SplitBlock
            | MountedEditorKeyCommand::InsertSoftBreak
            | MountedEditorKeyCommand::IndentList
            | MountedEditorKeyCommand::OutdentList
    ) {
        ensure_caret_visible(adapter, session, surface, view, range.head())?;
    }
    Ok(())
}

fn set_selection(
    adapter: &EditorIcedAdapter,
    session: SharedEditorSession,
    view: ViewId,
    selection: EditorSelection,
) -> Result<(), EditorError> {
    let revision = adapter.revision(session.clone())?;
    adapter.execute(
        session,
        EditorCommandOrigin::new(view),
        EditorCommand::new(revision, EditorCommandKind::SetSelection { selection }),
    )
}

fn moved_selection(
    selection: EditorSelection,
    target: DocumentPosition,
    extend: bool,
) -> EditorSelection {
    if extend {
        EditorSelection::new(selection.anchor(), target)
    } else {
        EditorSelection::new(target, target)
    }
}

fn ensure_caret_visible(
    adapter: &EditorIcedAdapter,
    session: SharedEditorSession,
    surface: &SurfaceHandle,
    view: ViewId,
    head: DocumentPosition,
) -> Result<(), EditorError> {
    let snapshot = adapter.view_snapshot(session.clone(), view)?;
    let Some(caret) = surface.geometry().caret(head) else {
        return Ok(());
    };
    let top = caret.y;
    let bottom = caret.y + caret.height;
    let delta = if top < 0.0 {
        top
    } else if bottom > snapshot.presentation.viewport.height {
        bottom - snapshot.presentation.viewport.height
    } else {
        return Ok(());
    };
    adapter.set_view_presentation(
        session,
        view,
        crate::MountedViewPresentation {
            pixel_scroll_y: (snapshot.presentation.pixel_scroll_y + delta).max(0.0),
            ..snapshot.presentation
        },
    )
}

fn is_supported_en_us(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|character| character.is_ascii_graphic() || matches!(character, ' ' | '\n' | '\t'))
}

/// Text supplied with the platform command modifier is an accelerator, not
/// manuscript input. Clipboard commands are handled above; the remaining
/// accelerators must reach the native shell without inserting their key text.
fn is_text_input(text: &str, modifiers: keyboard::Modifiers) -> bool {
    !modifiers.command() && is_supported_en_us(text)
}

fn mounted_key_command(
    key: keyboard::Key<&str>,
    modifiers: keyboard::Modifiers,
) -> Option<MountedEditorKeyCommand> {
    let extend = modifiers.contains(keyboard::Modifiers::SHIFT);
    match key {
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("a") =>
        {
            Some(MountedEditorKeyCommand::SelectAll)
        }
        keyboard::Key::Named(keyboard::key::Named::Enter)
            if modifiers.contains(keyboard::Modifiers::SHIFT) =>
        {
            Some(MountedEditorKeyCommand::InsertSoftBreak)
        }
        keyboard::Key::Named(keyboard::key::Named::Enter) => {
            Some(MountedEditorKeyCommand::SplitBlock)
        }
        keyboard::Key::Named(keyboard::key::Named::Tab)
            if modifiers.contains(keyboard::Modifiers::SHIFT) =>
        {
            Some(MountedEditorKeyCommand::OutdentList)
        }
        keyboard::Key::Named(keyboard::key::Named::Tab) => {
            Some(MountedEditorKeyCommand::IndentList)
        }
        keyboard::Key::Named(keyboard::key::Named::Backspace) => {
            Some(MountedEditorKeyCommand::Backspace)
        }
        keyboard::Key::Named(keyboard::key::Named::Delete) => Some(MountedEditorKeyCommand::Delete),
        keyboard::Key::Named(keyboard::key::Named::ArrowLeft) => {
            Some(MountedEditorKeyCommand::MoveLeft { extend })
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowRight) => {
            Some(MountedEditorKeyCommand::MoveRight { extend })
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowUp) => {
            Some(MountedEditorKeyCommand::MoveUp { extend })
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowDown) => {
            Some(MountedEditorKeyCommand::MoveDown { extend })
        }
        keyboard::Key::Named(keyboard::key::Named::Home) => {
            Some(MountedEditorKeyCommand::MoveLineStart { extend })
        }
        keyboard::Key::Named(keyboard::key::Named::End) => {
            Some(MountedEditorKeyCommand::MoveLineEnd { extend })
        }
        _ => None,
    }
}

fn clipboard_shortcut(
    key: keyboard::Key<&str>,
    modifiers: keyboard::Modifiers,
) -> Option<MountedEditorClipboardIntent> {
    match key {
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("c") =>
        {
            Some(MountedEditorClipboardIntent::Copy)
        }
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("x") =>
        {
            Some(MountedEditorClipboardIntent::Cut)
        }
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("v") =>
        {
            Some(MountedEditorClipboardIntent::Paste)
        }
        keyboard::Key::Character(value)
            if modifiers == (keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT)
                && value.eq_ignore_ascii_case("v") =>
        {
            Some(MountedEditorClipboardIntent::PasteWithoutFormatting)
        }
        _ => None,
    }
}

fn formatting_shortcut(
    key: keyboard::Key<&str>,
    modifiers: keyboard::Modifiers,
) -> Option<InlineMarkKind> {
    match key {
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("b") =>
        {
            Some(InlineMarkKind::Bold)
        }
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("i") =>
        {
            Some(InlineMarkKind::Italic)
        }
        keyboard::Key::Character(value)
            if modifiers == keyboard::Modifiers::COMMAND && value.eq_ignore_ascii_case("u") =>
        {
            Some(InlineMarkKind::Underline)
        }
        _ => None,
    }
}

/// A retained, ParchMint-owned host for one adapter-mounted Iced manuscript.
///
/// The only renderer type exposed is the final `Element` needed by the
/// production Iced composition. Session, view, cache, and Canvas state stay
/// owned by this crate.
#[derive(Clone)]
pub struct MountedEditorHost {
    adapter: EditorIcedAdapter,
    config: MountedEditorConfig,
    surface: SurfaceHandle,
}

impl MountedEditorHost {
    /// Mounts the real Iced surface from an already attached adapter view.
    pub fn mount(
        adapter: &EditorIcedAdapter,
        config: MountedEditorConfig,
    ) -> Result<Self, EditorError> {
        let surface = mounted_surface(
            adapter,
            config.session(),
            config.view(),
            config.block(),
            config.theme(),
        )?;
        Ok(Self {
            adapter: adapter.clone(),
            config,
            surface,
        })
    }

    pub fn config(&self) -> MountedEditorConfig {
        self.config.clone()
    }

    /// Builds an implementation-scoped Iced element for the outer UI crate.
    pub fn element(&self) -> Element<'static, MountedEditorMessage> {
        self.surface.element()
    }

    /// Builds an editor for a pane that already paints the manuscript surface.
    /// Standalone hosts keep their own background through [`Self::element`].
    pub fn element_on_manuscript_surface(&self) -> Element<'static, MountedEditorMessage> {
        self.surface.element_with_background(false)
    }

    /// Routes a Canvas interaction through the shared editor session.
    ///
    /// `document_changed` tells the outer UI whether it should schedule its
    /// existing persistence and reprojection work.
    pub fn update(
        &self,
        message: MountedEditorMessage,
    ) -> Result<MountedEditorUpdate, EditorError> {
        let update = self.update_without_refresh(message)?;
        self.surface.refresh_from_adapter(
            &self.adapter,
            self.config.session(),
            self.config.view(),
            self.config.block(),
        )?;
        Ok(update)
    }

    pub(crate) fn update_without_refresh(
        &self,
        message: MountedEditorMessage,
    ) -> Result<MountedEditorUpdate, EditorError> {
        let before = self.adapter.revision(self.config.session())?;
        apply_surface_message(
            &self.adapter,
            self.config.session(),
            self.config.view(),
            Some(&self.surface),
            message,
        )?;
        let revision = self.adapter.revision(self.config.session())?;
        let active_style = self
            .adapter
            .active_style(self.config.session(), self.config.view())?;
        Ok(MountedEditorUpdate {
            revision,
            document_changed: revision != before,
            active_style,
        })
    }

    /// Visible selection bounds in pane-local coordinates, for anchored controls.
    pub fn selection_anchor(&self) -> Option<EditorRectangle> {
        let content = self
            .surface
            .content
            .lock()
            .expect("mounted editor surface mutex poisoned");
        if content.selection.anchor() == content.selection.head() {
            return None;
        }
        content
            .geometry
            .selection_rectangles(content.selection)
            .into_iter()
            .rfind(|rect| rect.y >= 0.0 && rect.y + rect.height + 40.0 <= content.viewport.height)
    }

    pub fn action_anchor(&self) -> Option<EditorRectangle> {
        self.selection_anchor().or_else(|| {
            let content = self
                .surface
                .content
                .lock()
                .expect("mounted editor surface mutex poisoned");
            content.geometry.caret(content.selection.head())
        })
    }

    /// The paragraph type under this view's caret.
    pub fn active_block_kind(&self) -> Option<parchmint_editor_api::SemanticBlockKind> {
        let content = self
            .surface
            .content
            .lock()
            .expect("mounted editor surface mutex poisoned");
        content.geometry.block_kind_at(content.selection.head())
    }

    pub fn active_style(&self) -> Result<StyleId, EditorError> {
        self.adapter
            .active_style(self.config.session(), self.config.view())
    }

    /// Returns the pane allocation currently retained by the mounted surface.
    pub fn viewport(&self) -> EditorViewport {
        self.surface
            .content
            .lock()
            .expect("mounted editor surface mutex poisoned")
            .viewport
    }

    /// Reflows this pane to the logical size assigned by the outer Iced layout.
    /// Native hosts should call this when the pane allocation changes.
    pub fn resize(&self, viewport: EditorViewport) -> Result<(), EditorError> {
        apply_surface_message(
            &self.adapter,
            self.config.session(),
            self.config.view(),
            Some(&self.surface),
            MountedEditorMessage::ViewportChanged(viewport),
        )?;
        self.refresh()
    }

    /// Refreshes retained Canvas state after the outer UI has advanced a frame.
    pub fn refresh(&self) -> Result<(), EditorError> {
        self.surface.refresh_from_adapter(
            &self.adapter,
            self.config.session(),
            self.config.view(),
            self.config.block(),
        )
    }

    /// Restores logical editor focus without moving the caret or selection.
    pub fn restore_focus(&self) -> Result<(), EditorError> {
        let snapshot = self
            .adapter
            .view_snapshot(self.config.session(), self.config.view())?;
        self.adapter.set_view_presentation(
            self.config.session(),
            self.config.view(),
            crate::MountedViewPresentation {
                focused: true,
                ..snapshot.presentation
            },
        )?;
        self.surface.refresh_from_adapter(
            &self.adapter,
            self.config.session(),
            self.config.view(),
            self.config.block(),
        )
    }

    /// Scrolls just enough to reveal a document position using retained layout.
    pub fn reveal_position(&self, position: DocumentPosition) -> Result<(), EditorError> {
        if self.surface.geometry().caret(position).is_none() {
            return Err(EditorError::InvalidCommand {
                reason: "document position has no editor geometry",
            });
        }
        ensure_caret_visible(
            &self.adapter,
            self.config.session(),
            &self.surface,
            self.config.view(),
            position,
        )?;
        self.refresh()
    }

    /// Releases input ownership when another document pane becomes active.
    pub fn blur(&self) -> Result<(), EditorError> {
        if self.surface.is_focused() {
            self.update(MountedEditorMessage::Blur)?;
        }
        Ok(())
    }

    /// Rebinds only the semantic colors; the shared session is unaffected.
    pub fn set_theme(&mut self, theme: EditorSurfaceTheme) {
        self.config.theme = theme;
        self.surface.set_theme(theme);
    }
}

fn fill_rectangle(frame: &mut Frame, rectangle: EditorRectangle, color: Color) {
    let path = Path::rectangle(
        Point::new(rectangle.x, rectangle.y),
        Size::new(rectangle.width, rectangle.height),
    );
    frame.fill(&path, color);
}

fn draw_scalar_text(frame: &mut Frame, scalar: &EditorScalarGeometry, theme: EditorSurfaceTheme) {
    if scalar.character == '\n' || scalar.character == '\t' {
        return;
    }
    if let Some(kind) = scalar.atomic {
        if kind == AtomicBlockKind::SceneBreak {
            draw_atomic_block(frame, scalar, kind, theme);
        }
        return;
    }
    if let Some(marker) = scalar.list_marker {
        frame.fill_text(Text {
            content: if marker == 0 {
                "•".to_owned()
            } else {
                format!("{marker}.")
            },
            position: Point::new(scalar.bounds.x - 20.0, scalar.bounds.y),
            color: theme.text().iced(),
            size: iced::Pixels::from(16.0),
            ..Text::default()
        });
    }
    let raised = scalar.superscript;
    let lowered = scalar.subscript;
    let small_caps = scalar.small_caps && scalar.character.is_lowercase();
    frame.fill_text(Text {
        content: if scalar.small_caps {
            scalar.character.to_uppercase().collect()
        } else {
            scalar.character.to_string()
        },
        position: Point::new(
            scalar.bounds.x,
            scalar.bounds.y
                + scalar.text_offset_y
                + if raised {
                    -scalar.bounds.height * 0.25
                } else if lowered {
                    scalar.bounds.height * 0.25
                } else {
                    0.0
                },
        ),
        color: if scalar.link {
            theme.link().iced()
        } else {
            theme.text().iced()
        },
        size: iced::Pixels::from(if raised || lowered || small_caps {
            scalar.font_size * 0.75
        } else {
            scalar.font_size
        }),
        font: iced::Font {
            family: match scalar.font_family {
                EditorFontFamily::SansSerif => iced::font::Family::Name("Source Sans 3"),
                EditorFontFamily::Serif => iced::font::Family::Name("Source Serif 4"),
                EditorFontFamily::Monospace => iced::font::Family::Monospace,
            },
            weight: if scalar.bold || scalar.font_weight >= 700 {
                iced::font::Weight::Bold
            } else if scalar.font_weight >= 500 {
                if scalar.font_family == EditorFontFamily::Serif {
                    iced::font::Weight::Semibold
                } else {
                    iced::font::Weight::Medium
                }
            } else {
                iced::font::Weight::Normal
            },
            style: if scalar.italic || scalar.block_italic {
                iced::font::Style::Italic
            } else {
                iced::font::Style::Normal
            },
            ..iced::Font::default()
        },
        ..Text::default()
    });
}

fn draw_atomic_block(
    frame: &mut Frame,
    scalar: &EditorScalarGeometry,
    kind: AtomicBlockKind,
    theme: EditorSurfaceTheme,
) {
    match kind {
        AtomicBlockKind::SceneBreak => frame.fill_text(Text {
            content: "✳".to_owned(),
            position: Point::new(scalar.bounds.x, scalar.bounds.y),
            color: theme.text().iced(),
            size: iced::Pixels::from(20.0),
            font: iced::Font::with_name("Source Serif 4"),
            ..Text::default()
        }),
        AtomicBlockKind::PageBreak => {
            let line = EditorRectangle {
                x: scalar.bounds.x,
                y: scalar.bounds.y + scalar.bounds.height * 0.5,
                width: 96.0,
                height: 1.0,
            };
            fill_rectangle(frame, line, theme.text().iced());
            fill_rectangle(
                frame,
                EditorRectangle {
                    y: line.y + 3.0,
                    ..line
                },
                theme.text().iced(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, path::PathBuf};

    use iced::{Settings, Size, Theme};
    use iced_test::{Simulator, core::renderer::Headless, simulator::Snapshot};
    use parchmint_editor_api::{CanonicalComment, CanonicalDocumentLoad, CommentId, DocumentId};

    use super::*;
    use crate::layout::{EditorViewport, VisibleEditorBlock};
    use crate::{EditorIcedConfig, EditorResourceLimits};

    fn regression_layout_metrics() -> crate::EditorLayoutMetrics {
        crate::EditorLayoutMetrics {
            inset_x: 16.0,
            inset_y: 16.0,
            scalar_width: 8.0,
            line_height: 20.0,
            caret_width: 1.0,
        }
    }

    #[test]
    fn editor_wheel_burst_accelerates_and_reversal_clears_pending_scroll() {
        let start = Instant::now();
        let mut state = SurfaceState::default();
        for tick in 0..6 {
            state.wheel(-180.0, start + Duration::from_millis(tick * 12));
        }
        assert!(state.scroll_inertia_y < -160.0);
        assert!(state.scroll_inertia_y >= -SurfaceState::MOMENTUM_LIMIT);
        state.wheel(60.0, start + Duration::from_millis(80));
        assert_eq!(state.pending_scroll_y, 60.0);
        assert!(state.scroll_inertia_y > 0.0);
        state.clear_scroll();
        assert!(!state.scroll_active());
    }

    #[test]
    fn editor_momentum_retains_motion_after_a_short_flick() {
        let start = Instant::now();
        let mut state = SurfaceState::default();
        state.wheel(-180.0, start);
        state.last_scroll_step = Some(start + Duration::from_millis(32));
        let initial = state.scroll_inertia_y;
        for frame in 1..=10 {
            state.next_scroll_step(start + Duration::from_millis(32 + frame * 16));
        }
        assert!(state.scroll_inertia_y.abs() > initial.abs() * 0.40);
    }

    #[test]
    fn drawing_cache_reuses_unchanged_lines_and_invalidates_paint_changes() {
        let renderer = iced::futures::executor::block_on(<Renderer as Headless>::new(
            iced::Font::DEFAULT,
            iced::Pixels(16.0),
            Some("tiny-skia"),
        ))
        .expect("headless software renderer");
        let mut cache = SurfaceDrawingCache::default();
        let mut prior_text = None;
        for step in 0..7 {
            let viewport =
                EditorViewport::new(if step == 5 { 260.0 } else { 300.0 }, 160.0).unwrap();
            let input = VisibleEditorBlock::new(
                BlockId::from_bytes([92; 16]),
                if step == 2 {
                    "first x\nlast"
                } else {
                    "first\nlast"
                },
                if step == 1 { 100.into() } else { 0.into() },
            );
            let content = SurfaceContent {
                geometry: BlockLayoutGeometry::build(
                    &input,
                    viewport,
                    if step == 6 { 10.0 } else { 0.0 },
                    regression_layout_metrics(),
                    None,
                )
                .unwrap(),
                selection: EditorSelection::new(0.into(), (step as u64).into()),
                focused: step != 3,
                viewport,
                theme: if step == 4 {
                    EditorSurfaceTheme::dark()
                } else {
                    EditorSurfaceTheme::light()
                },
                spellcheck: vec![],
                comments: vec![],
            };
            let size = Size::new(viewport.width, viewport.height);
            let (_, lines) = cache.draw(&renderer, size, &content, true);
            let (_, fresh) = SurfaceDrawingCache::default().draw(&renderer, size, &content, true);
            assert_eq!(lines.len(), fresh.len());
            for (line, fresh) in lines.iter().zip(&fresh) {
                assert_eq!(
                    format!("{line:?}"),
                    format!("{fresh:?}"),
                    "stale cached paint at step {step}"
                );
            }
            let last = *cache.repaint_counts.last().expect("visible line");
            if let Some(prior) = prior_text {
                if step <= 3 {
                    assert_eq!(
                        prior, last,
                        "unchanged last line was rebuilt at step {step}"
                    );
                } else {
                    assert!(prior < last, "paint change was missed at step {step}");
                }
            }
            prior_text = Some(last);
        }
        assert_eq!(cache.lines.len(), 2, "retain only visible lines");
    }

    fn deterministic_settings() -> Settings {
        // The production editor ships these faces. Loading them explicitly
        // keeps tiny-skia snapshot hashes independent of runner font caches.
        Settings {
            default_font: iced::Font::with_name("Source Sans 3"),
            fonts: vec![
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-Regular.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-Medium.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-Semibold.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-Bold.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-serif-4/SourceSerif4-Regular.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-serif-4/SourceSerif4-Bold.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-serif-4/SourceSerif4-It.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-serif-4/SourceSerif4-BoldIt.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-serif-4/SourceSerif4-Semibold.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-serif-4/SourceSerif4-SemiboldIt.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-It.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-BoldIt.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-MediumIt.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../parchmint-ui-iced/assets/fonts/source-sans-3/SourceSans3-SemiboldIt.ttf"
                )),
            ],
            ..Settings::default()
        }
    }

    fn focused_mounted_canvas_simulator() -> Simulator<'static, MountedEditorMessage> {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            layout_metrics: regression_layout_metrics(),
            ..EditorIcedConfig::default()
        })
        .expect("adapter");
        let document = DocumentId::from_bytes([63; 16]);
        let block = BlockId::from_bytes([63; 16]);
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(document, "shortcut regression"))
            .expect("session");
        let view = ViewId::from_bytes([64; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(63, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        let viewport = EditorViewport::new(240.0, 100.0).expect("viewport");
        adapter
            .set_view_presentation(
                session.clone(),
                view,
                crate::MountedViewPresentation {
                    focused: true,
                    pixel_scroll_y: 0.0,
                    viewport,
                },
            )
            .expect("focus mounted view");
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "shortcut regression",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        let surface = mounted_surface(&adapter, session, view, block, EditorSurfaceTheme::light())
            .expect("mounted surface");
        let mut simulator = Simulator::with_size(
            deterministic_settings(),
            Size::new(viewport.width, viewport.height),
            surface.element(),
        );

        simulator
            .snapshot(&Theme::Light)
            .expect("render focused mounted canvas");
        simulator
    }

    fn key_pressed(
        character: &str,
        modifiers: keyboard::Modifiers,
        text: Option<&str>,
    ) -> iced::Event {
        let key = keyboard::Key::Character(character.into());

        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: text.map(Into::into),
            repeat: false,
        })
    }

    #[test]
    fn canvas_clip_bounds_stay_local_to_the_allocated_pane() {
        assert_eq!(
            canvas_clip_bounds(Rectangle {
                x: 440.0,
                y: 176.0,
                width: 389.0,
                height: 736.0,
            }),
            Rectangle {
                x: 0.0,
                y: 0.0,
                width: 389.0,
                height: 736.0,
            },
        );
    }

    #[test]
    fn primary_modifier_maps_copy_cut_paste_and_plain_paste_shortcuts() {
        for (key, expected) in [
            ("c", MountedEditorClipboardIntent::Copy),
            ("X", MountedEditorClipboardIntent::Cut),
            ("v", MountedEditorClipboardIntent::Paste),
        ] {
            assert_eq!(
                clipboard_shortcut(keyboard::Key::Character(key), keyboard::Modifiers::COMMAND,),
                Some(expected)
            );
        }
        assert_eq!(
            clipboard_shortcut(keyboard::Key::Character("c"), keyboard::Modifiers::NONE),
            None
        );
        assert_eq!(
            clipboard_shortcut(
                keyboard::Key::Character("v"),
                keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            ),
            Some(MountedEditorClipboardIntent::PasteWithoutFormatting)
        );
        assert_eq!(
            clipboard_shortcut(
                keyboard::Key::Character("c"),
                keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            ),
            None
        );
        assert_eq!(
            clipboard_shortcut(keyboard::Key::Character("b"), keyboard::Modifiers::COMMAND,),
            None
        );
        assert_eq!(
            formatting_shortcut(keyboard::Key::Character("B"), keyboard::Modifiers::COMMAND),
            Some(InlineMarkKind::Bold)
        );
        assert_eq!(
            formatting_shortcut(keyboard::Key::Character("i"), keyboard::Modifiers::COMMAND),
            Some(InlineMarkKind::Italic)
        );
        assert_eq!(
            formatting_shortcut(keyboard::Key::Character("u"), keyboard::Modifiers::COMMAND),
            Some(InlineMarkKind::Underline)
        );
    }

    #[test]
    fn command_accelerator_text_is_not_inserted_into_the_manuscript() {
        assert!(is_text_input("s", keyboard::Modifiers::NONE));
        assert!(is_text_input("S", keyboard::Modifiers::SHIFT));
        assert!(!is_text_input("s", keyboard::Modifiers::COMMAND));
        assert!(!is_text_input(
            "z",
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
        ));
    }

    #[test]
    fn focused_mounted_canvas_routes_shortcuts_without_accelerator_text_input() {
        let mut simulator = focused_mounted_canvas_simulator();

        assert_eq!(
            simulator.simulate([key_pressed("c", keyboard::Modifiers::COMMAND, Some("c"),)]),
            vec![iced::event::Status::Captured],
            "the focused canvas owns clipboard shortcuts"
        );
        assert_eq!(
            simulator.simulate([key_pressed("s", keyboard::Modifiers::COMMAND, Some("s"),)]),
            vec![iced::event::Status::Ignored],
            "file accelerators stay available to outer native routing"
        );
        assert_eq!(
            simulator.simulate([key_pressed("a", keyboard::Modifiers::COMMAND, Some("a"),)]),
            vec![iced::event::Status::Captured],
            "the focused canvas owns supported editor key commands"
        );
        assert_eq!(
            simulator.simulate([key_pressed("b", keyboard::Modifiers::COMMAND, Some("b"),)]),
            vec![iced::event::Status::Captured],
            "the focused canvas owns standard formatting shortcuts"
        );

        assert_eq!(
            simulator.into_messages().collect::<Vec<_>>(),
            vec![
                MountedEditorMessage::Clipboard(MountedEditorClipboardIntent::Copy),
                MountedEditorMessage::KeyCommand(MountedEditorKeyCommand::SelectAll),
                MountedEditorMessage::ToggleInlineMark(InlineMarkKind::Bold),
            ],
            "clipboard and editor commands emit once; command text is never manuscript input"
        );
    }

    #[test]
    fn structural_keys_map_before_scalar_text_input() {
        assert_eq!(
            mounted_key_command(
                keyboard::Key::Named(keyboard::key::Named::Enter),
                keyboard::Modifiers::NONE,
            ),
            Some(MountedEditorKeyCommand::SplitBlock)
        );
        assert_eq!(
            mounted_key_command(
                keyboard::Key::Named(keyboard::key::Named::Enter),
                keyboard::Modifiers::SHIFT,
            ),
            Some(MountedEditorKeyCommand::InsertSoftBreak)
        );
        assert_eq!(
            mounted_key_command(
                keyboard::Key::Named(keyboard::key::Named::Tab),
                keyboard::Modifiers::SHIFT,
            ),
            Some(MountedEditorKeyCommand::OutdentList)
        );
        assert_eq!(
            mounted_key_command(
                keyboard::Key::Named(keyboard::key::Named::ArrowDown),
                keyboard::Modifiers::SHIFT,
            ),
            Some(MountedEditorKeyCommand::MoveDown { extend: true })
        );
        assert_eq!(
            mounted_key_command(
                keyboard::Key::Named(keyboard::key::Named::Home),
                keyboard::Modifiers::NONE,
            ),
            Some(MountedEditorKeyCommand::MoveLineStart { extend: false })
        );
        assert_eq!(
            mounted_key_command(keyboard::Key::Character("a"), keyboard::Modifiers::COMMAND,),
            Some(MountedEditorKeyCommand::SelectAll)
        );
    }

    #[test]
    fn mounted_navigation_extends_selection_and_scroll_is_clamped_to_content() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            layout_metrics: regression_layout_metrics(),
            ..EditorIcedConfig::default()
        })
        .expect("adapter");
        let document = DocumentId::from_bytes([51; 16]);
        let block = BlockId::from_bytes([51; 16]);
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(document, "abc\ndef"))
            .expect("session");
        let view = ViewId::from_bytes([52; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(52, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        let viewport = EditorViewport::new(200.0, 20.0).expect("viewport");
        adapter
            .set_view_presentation(
                session.clone(),
                view,
                crate::MountedViewPresentation::new(viewport),
            )
            .expect("presentation");
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "abc\ndef",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        let mounted = MountedEditorHost::mount(
            &adapter,
            MountedEditorConfig::new(session.clone(), view, block, EditorSurfaceTheme::light()),
        )
        .expect("mounted host");

        mounted
            .update(MountedEditorMessage::Focus(1.into()))
            .expect("focus");
        mounted
            .update(MountedEditorMessage::KeyCommand(
                MountedEditorKeyCommand::MoveDown { extend: false },
            ))
            .expect("move down");
        assert_eq!(
            adapter.selection(session.clone(), view).expect("selection"),
            EditorSelection::new(5.into(), 5.into())
        );
        mounted
            .update(MountedEditorMessage::KeyCommand(
                MountedEditorKeyCommand::MoveLineStart { extend: true },
            ))
            .expect("extend to line start");
        assert_eq!(
            adapter.selection(session.clone(), view).expect("selection"),
            EditorSelection::new(5.into(), 4.into())
        );
        mounted
            .update(MountedEditorMessage::KeyCommand(
                MountedEditorKeyCommand::SelectAll,
            ))
            .expect("select all");
        assert_eq!(
            adapter.selection(session.clone(), view).expect("selection"),
            EditorSelection::new(0.into(), 7.into())
        );
        mounted
            .update(MountedEditorMessage::Scroll {
                delta_y: 10_000.0,
                viewport,
            })
            .expect("bounded scroll");
        let snapshot = adapter.view_snapshot(session, view).expect("snapshot");
        assert!(snapshot.presentation.pixel_scroll_y > 0.0);
        assert!(snapshot.presentation.pixel_scroll_y < 10_000.0);
    }

    #[test]
    fn mounted_tab_inserts_literal_text_outside_lists() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig::default()).expect("adapter");
        let document = DocumentId::from_bytes([61; 16]);
        let block = BlockId::from_bytes([61; 16]);
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(document, "abc"))
            .expect("session");
        let view = ViewId::from_bytes([62; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(62, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        let viewport = EditorViewport::new(200.0, 80.0).expect("viewport");
        adapter
            .set_view_presentation(
                session.clone(),
                view,
                crate::MountedViewPresentation::new(viewport),
            )
            .expect("presentation");
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "abc",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        let mounted = MountedEditorHost::mount(
            &adapter,
            MountedEditorConfig::new(session.clone(), view, block, EditorSurfaceTheme::light()),
        )
        .expect("mounted host");

        mounted
            .update(MountedEditorMessage::Focus(1.into()))
            .expect("focus");
        mounted
            .update(MountedEditorMessage::KeyCommand(
                MountedEditorKeyCommand::IndentList,
            ))
            .expect("literal tab");

        assert_eq!(
            adapter
                .primary_visible_block(session)
                .expect("document")
                .text(),
            "a\tbc"
        );
    }

    #[test]
    fn links_preview_open_and_copy_the_exact_destination_without_moving_the_caret() {
        let url = "https://example.com/chapter?draft=2#notes";
        let semantic = parchmint_editor_api::SemanticDocument::new(vec![
            parchmint_editor_api::SemanticBlock::new(
                BlockId::from_bytes([89; 16]),
                parchmint_editor_api::SemanticBlockKind::Paragraph,
                None,
                "link plain",
                vec![parchmint_editor_api::SemanticMarkRange::new(
                    EditorSelection::new(0.into(), 4.into()),
                    parchmint_editor_api::SemanticInlineMark::Link(url.into()),
                )],
            ),
        ]);
        let viewport = EditorViewport::new(300.0, 120.0).unwrap();
        let geometry = BlockLayoutGeometry::build(
            &VisibleEditorBlock::from_semantic(BlockId::from_bytes([89; 16]), &semantic, 0.into()),
            viewport,
            0.0,
            crate::EditorLayoutMetrics::default(),
            None,
        )
        .unwrap();
        let glyph = geometry.draw_scalars()[1].bounds;
        let point = Point::new(glyph.x + glyph.width / 2.0, glyph.y + glyph.height / 2.0);
        assert_eq!(geometry.link_at(point.x, point.y), Some(url));
        assert_eq!(geometry.link_at(290.0, point.y), None);
        let surface = EditorSurface {
            content: Arc::new(Mutex::new(SurfaceContent {
                geometry,
                selection: EditorSelection::new(6.into(), 6.into()),
                focused: true,
                viewport,
                theme: EditorSurfaceTheme::light(),
                spellcheck: vec![],
                comments: vec![],
            })),
            paint_background: true,
        };
        let mut state = SurfaceState::default();
        let bounds = Rectangle::with_size(Size::new(300.0, 120.0));
        let cursor = mouse::Cursor::Available(point);
        assert_eq!(
            canvas::Program::mouse_interaction(&surface, &state, bounds, cursor),
            mouse::Interaction::Text,
        );
        assert_eq!(
            canvas::Program::mouse_interaction(
                &surface,
                &state,
                bounds,
                mouse::Cursor::Unavailable
            ),
            mouse::Interaction::default(),
        );
        canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
            bounds,
            cursor,
        );
        assert_eq!(state.hovered_link.as_deref(), Some(url));
        state.modifiers = keyboard::Modifiers::COMMAND;
        let action = canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            cursor,
        )
        .unwrap();
        assert_eq!(
            action.into_inner().0,
            Some(MountedEditorMessage::OpenLink(url.into()))
        );
        assert!(state.drag_anchor.is_none());
        let action = canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
            bounds,
            cursor,
        )
        .unwrap();
        assert!(
            matches!(action.into_inner().0, Some(MountedEditorMessage::OpenSpellingMenu { link_target: Some(target), .. }) if target == url)
        );
        canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(290.0, 90.0),
            }),
            bounds,
            mouse::Cursor::Available(Point::new(290.0, 90.0)),
        );
        assert!(state.hovered_link.is_none());
        assert_eq!(
            canvas::Program::mouse_interaction(
                &surface,
                &state,
                bounds,
                mouse::Cursor::Available(Point::new(290.0, 90.0)),
            ),
            mouse::Interaction::Text,
        );
        surface.content.lock().unwrap().geometry = BlockLayoutGeometry::build(
            &VisibleEditorBlock::new(BlockId::from_bytes([89; 16]), "link plain", 0.into()),
            viewport,
            0.0,
            crate::EditorLayoutMetrics::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            canvas::Program::mouse_interaction(&surface, &state, bounds, cursor),
            mouse::Interaction::Text,
        );
    }

    #[test]
    fn canvas_drag_and_shift_click_preserve_the_directional_selection_anchor() {
        let viewport = EditorViewport::new(200.0, 80.0).expect("viewport");
        let geometry = BlockLayoutGeometry::build(
            &VisibleEditorBlock::new(
                BlockId::from_bytes([53; 16]),
                "abcd",
                DocumentPosition::default(),
            ),
            viewport,
            0.0,
            crate::EditorLayoutMetrics::default(),
            None,
        )
        .expect("geometry");
        let first = geometry.draw_scalars()[0].bounds;
        let fourth = geometry.draw_scalars()[3].bounds;
        let content = Arc::new(Mutex::new(SurfaceContent {
            geometry,
            selection: EditorSelection::new(0.into(), 0.into()),
            focused: false,
            viewport,
            theme: EditorSurfaceTheme::light(),
            spellcheck: Vec::new(),
            comments: Vec::new(),
        }));
        let surface = EditorSurface {
            content: Arc::clone(&content),
            paint_background: true,
        };
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 80.0));
        let mut state = SurfaceState::default();

        let press = canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(Point::new(first.x, first.y)),
        );
        let (message, _, _) = press.expect("press action").into_inner();
        assert_eq!(message, Some(MountedEditorMessage::Focus(0.into())));

        let drag = canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(fourth.x, fourth.y),
            }),
            bounds,
            mouse::Cursor::Available(Point::new(fourth.x, fourth.y)),
        );
        let (message, _, _) = drag.expect("drag action").into_inner();
        assert_eq!(
            message,
            Some(MountedEditorMessage::SetSelection(EditorSelection::new(
                0.into(),
                3.into(),
            )))
        );

        content.lock().expect("content").selection = EditorSelection::new(1.into(), 1.into());
        state.drag_anchor = None;
        state.modifiers = keyboard::Modifiers::SHIFT;
        let shift_press = canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(Point::new(fourth.x, fourth.y)),
        );
        let (message, _, _) = shift_press.expect("shift press action").into_inner();
        assert_eq!(
            message,
            Some(MountedEditorMessage::SetSelection(EditorSelection::new(
                1.into(),
                3.into(),
            )))
        );

        let blur = canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(Point::new(-1.0, -1.0)),
        );
        let (message, _, _) = blur
            .expect("outside pointer press blurs the editor")
            .into_inner();
        assert_eq!(message, Some(MountedEditorMessage::Blur));
        assert!(!state.focused);
        assert!(!content.lock().expect("content").focused);
    }

    #[test]
    fn focused_caret_blinks_and_keyboard_input_restores_it() {
        let viewport = EditorViewport::new(200.0, 80.0).unwrap();
        let geometry = BlockLayoutGeometry::build(
            &VisibleEditorBlock::new(BlockId::from_bytes([54; 16]), "abc", 0.into()),
            viewport,
            0.0,
            crate::EditorLayoutMetrics::default(),
            None,
        )
        .unwrap();
        let surface = EditorSurface {
            content: Arc::new(Mutex::new(SurfaceContent {
                geometry,
                selection: EditorSelection::new(0.into(), 0.into()),
                focused: true,
                viewport,
                theme: EditorSurfaceTheme::light(),
                spellcheck: Vec::new(),
                comments: Vec::new(),
            })),
            paint_background: true,
        };
        let mut state = SurfaceState::default();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 80.0));
        let start = Instant::now();
        canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Window(iced::window::Event::RedrawRequested(start)),
            bounds,
            mouse::Cursor::Unavailable,
        );
        assert!(surface.draws_focused_caret(&state, &surface.content()));
        canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Window(iced::window::Event::RedrawRequested(
                start + Duration::from_millis(530),
            )),
            bounds,
            mouse::Cursor::Unavailable,
        );
        assert!(!surface.draws_focused_caret(&state, &surface.content()));
        canvas::Program::update(
            &surface,
            &mut state,
            &iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character("a".into()),
                modified_key: keyboard::Key::Character("a".into()),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::NONE,
                text: Some("a".into()),
                repeat: false,
            }),
            bounds,
            mouse::Cursor::Unavailable,
        );
        assert!(surface.draws_focused_caret(&state, &surface.content()));
    }

    #[test]
    fn canvas_double_and_triple_click_select_word_and_paragraph() {
        let viewport = EditorViewport::new(200.0, 80.0).expect("viewport");
        let geometry = BlockLayoutGeometry::build(
            &VisibleEditorBlock::new(
                BlockId::from_bytes([54; 16]),
                "alpha beta",
                DocumentPosition::default(),
            ),
            viewport,
            0.0,
            crate::EditorLayoutMetrics::default(),
            None,
        )
        .expect("geometry");
        let beta = geometry.draw_scalars()[7].bounds;
        let content = Arc::new(Mutex::new(SurfaceContent {
            geometry,
            selection: EditorSelection::new(0.into(), 0.into()),
            focused: false,
            viewport,
            theme: EditorSurfaceTheme::light(),
            spellcheck: Vec::new(),
            comments: Vec::new(),
        }));
        let surface = EditorSurface {
            content,
            paint_background: true,
        };
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 80.0));
        let cursor = mouse::Cursor::Available(Point::new(beta.x, beta.y));
        let mut state = SurfaceState::default();
        let press = |state: &mut SurfaceState| {
            let action = canvas::Program::update(
                &surface,
                state,
                &iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                bounds,
                cursor,
            )
            .expect("click action");
            action.into_inner().0.expect("click message")
        };
        let release = |state: &mut SurfaceState| {
            let _ = canvas::Program::update(
                &surface,
                state,
                &iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                bounds,
                cursor,
            );
        };

        assert_eq!(press(&mut state), MountedEditorMessage::Focus(7.into()));
        release(&mut state);
        assert_eq!(
            press(&mut state),
            MountedEditorMessage::SetSelection(EditorSelection::new(6.into(), 10.into()))
        );
        release(&mut state);
        assert_eq!(
            press(&mut state),
            MountedEditorMessage::SetSelection(EditorSelection::new(0.into(), 10.into()))
        );
    }

    fn assert_tiny_skia_golden(snapshot: &Snapshot, stem: &str) {
        let renderer = format!("{snapshot:?}");
        assert!(
            renderer.contains("renderer: \"tiny-skia\""),
            "headless snapshot requires the pinned tiny-skia renderer: {renderer}"
        );
        let golden = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(format!("{stem}.sha256"));
        let checked_in_golden = golden.with_file_name(format!("{stem}-tiny-skia.sha256"));
        assert!(
            checked_in_golden.is_file(),
            "checked-in tiny-skia snapshot hash is required"
        );
        assert!(
            snapshot
                .matches_hash(&golden)
                .expect("compare checked-in tiny-skia snapshot hash")
        );
    }

    #[test]
    fn retained_surface_focus_handoff_clears_state_and_input() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig::default()).expect("adapter");
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(
                DocumentId::from_bytes([35; 16]),
                "alpha",
            ))
            .expect("session");
        let left = ViewId::from_bytes([3; 16]);
        let right = ViewId::from_bytes([4; 16]);
        for (number, view) in [(3, left), (4, right)] {
            let host = adapter
                .create_view_host(
                    parchmint_platform_api::WindowCapability::new(number, 1),
                    view,
                )
                .expect("host");
            adapter
                .attach_view(session.clone(), view, host)
                .expect("mount");
        }
        let viewport = EditorViewport::new(240.0, 100.0).expect("viewport");
        adapter
            .set_view_presentation(
                session.clone(),
                left,
                crate::MountedViewPresentation {
                    focused: true,
                    pixel_scroll_y: 0.0,
                    viewport,
                },
            )
            .expect("focus left view");
        let block = BlockId::from_bytes([35; 16]);
        adapter
            .cache_visible_blocks(
                session.clone(),
                left,
                [VisibleEditorBlock::new(
                    block,
                    "alpha",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        let surface = mounted_surface(
            &adapter,
            session.clone(),
            left,
            block,
            EditorSurfaceTheme::light(),
        )
        .expect("surface");
        let element = surface.element();
        let mut simulator = Simulator::with_size(
            deterministic_settings(),
            Size::new(viewport.width, viewport.height),
            element,
        );
        simulator.snapshot(&Theme::Light).expect("focused snapshot");
        assert!(surface.is_focused());

        adapter
            .set_view_presentation(
                session.clone(),
                right,
                crate::MountedViewPresentation {
                    focused: true,
                    pixel_scroll_y: 0.0,
                    viewport,
                },
            )
            .expect("focus right view");
        surface
            .refresh_from_adapter(&adapter, session.clone(), left, block)
            .expect("refresh handed-off surface");
        assert!(!surface.is_focused());
        simulator
            .snapshot(&Theme::Light)
            .expect("unfocused snapshot");
        assert_eq!(simulator.typewrite("A"), iced::event::Status::Ignored);
    }

    #[test]
    fn unknown_surface_focus_does_not_mutate_other_view_focus() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig::default()).expect("adapter");
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(
                DocumentId::from_bytes([36; 16]),
                "alpha",
            ))
            .expect("session");
        let mounted = ViewId::from_bytes([5; 16]);
        let missing = ViewId::from_bytes([6; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(5, 1), mounted)
            .expect("host");
        adapter
            .attach_view(session.clone(), mounted, host)
            .expect("mount");
        adapter
            .set_view_presentation(
                session.clone(),
                mounted,
                crate::MountedViewPresentation {
                    focused: true,
                    pixel_scroll_y: 0.0,
                    viewport: EditorViewport::new(240.0, 100.0).expect("viewport"),
                },
            )
            .expect("focus mounted view");

        let result = apply_surface_message(
            &adapter,
            session.clone(),
            missing,
            None,
            MountedEditorMessage::Focus(DocumentPosition::default()),
        );
        assert!(matches!(
            result,
            Err(parchmint_editor_api::EditorError::UnknownView { view }) if view == missing
        ));
        assert!(
            adapter
                .view_snapshot(session, mounted)
                .expect("mounted view")
                .presentation
                .focused
        );
    }

    #[test]
    fn simulator_mounts_adapter_surface_and_propagates_focus_scroll_input() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            resource_limits: EditorResourceLimits {
                max_visible_blocks_per_view: 6,
                ..EditorResourceLimits::default()
            },
            layout_metrics: regression_layout_metrics(),
            ..EditorIcedConfig::default()
        })
        .expect("adapter");
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(
                DocumentId::from_bytes([33; 16]),
                "Title\nBody",
            ))
            .expect("session");
        let view = ViewId::from_bytes([1; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(1, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        let viewport = EditorViewport::new(240.0, 100.0).expect("viewport");
        adapter
            .set_view_presentation(
                session.clone(),
                view,
                crate::MountedViewPresentation {
                    pixel_scroll_y: 4.0,
                    focused: false,
                    viewport,
                },
            )
            .expect("presentation");
        let block = BlockId::from_bytes([33; 16]);
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "Title\nBody",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        assert_eq!(
            adapter
                .geometry(session.clone(), view, block)
                .expect("adapter geometry")
                .draw_scalars()[0]
                .bounds
                .y,
            12.0
        );
        let surface = mounted_surface(
            &adapter,
            session.clone(),
            view,
            block,
            EditorSurfaceTheme::light(),
        )
        .expect("mounted surface");
        let element = surface.element();
        let mut simulator = Simulator::with_size(
            deterministic_settings(),
            Size::new(viewport.width, viewport.height),
            element,
        );

        simulator.point_at(Point::new(24.0, 24.0));
        let statuses = simulator.simulate(iced_test::simulator::click());
        assert!(
            statuses
                .iter()
                .any(|status| status == &iced::event::Status::Captured)
        );
        assert_eq!(simulator.typewrite("A\n\t"), iced::event::Status::Captured);

        let focus = MountedEditorMessage::Focus(
            adapter
                .geometry(session.clone(), view, block)
                .expect("focus geometry")
                .hit_test(24.0, 24.0)
                .expect("focus position"),
        );
        for message in [
            focus,
            MountedEditorMessage::InsertText("A".into()),
            MountedEditorMessage::InsertText("\n".into()),
            MountedEditorMessage::InsertText("\t".into()),
        ] {
            apply_surface_message(&adapter, session.clone(), view, None, message)
                .expect("surface message reaches adapter");
        }
        assert_eq!(
            adapter.revision(session.clone()).expect("revision"),
            3.into()
        );
        assert!(
            adapter
                .view_snapshot(session.clone(), view)
                .expect("focused mounted view")
                .presentation
                .focused
        );

        let frame = adapter.next_frame(session.clone()).expect("next frame");
        assert_eq!(frame.revision(), 3.into());
        assert_eq!(frame.relayouts().len(), 1);
        let rendered = adapter
            .view_snapshot(session.clone(), view)
            .expect("updated mounted view");
        assert_eq!(rendered.rendered_revision, 3.into());
        let updated_geometry = adapter
            .geometry(session.clone(), view, block)
            .expect("updated geometry");
        assert!(
            updated_geometry
                .draw_scalars()
                .iter()
                .any(|scalar| scalar.character == 'A')
        );
        surface
            .refresh_from_adapter(&adapter, session.clone(), view, block)
            .expect("refresh retained surface");
        let updated_snapshot = simulator
            .snapshot(&Theme::Light)
            .expect("updated retained surface snapshot");
        assert_tiny_skia_golden(&updated_snapshot, "post_edit_surface");

        let messages = simulator.into_messages().collect::<Vec<_>>();
        assert!(matches!(
            messages.first(),
            Some(MountedEditorMessage::Focus(_))
        ));
        assert_eq!(
            &messages[1..],
            &[
                MountedEditorMessage::InsertText("A".into()),
                MountedEditorMessage::InsertText("\n".into()),
                MountedEditorMessage::InsertText("\t".into()),
            ]
        );
    }

    #[test]
    fn spelling_ranges_produce_visible_underline_geometry_and_secondary_hits() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            layout_metrics: regression_layout_metrics(),
            ..EditorIcedConfig::default()
        })
        .expect("adapter");
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(
                DocumentId::from_bytes([34; 16]),
                "teh",
            ))
            .expect("session");
        let view = ViewId::from_bytes([2; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(2, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        let viewport = EditorViewport::new(240.0, 100.0).expect("viewport");
        adapter
            .set_view_presentation(
                session.clone(),
                view,
                crate::MountedViewPresentation::new(viewport),
            )
            .expect("presentation");
        let block = BlockId::from_bytes([34; 16]);
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "teh",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        let range = EditorSelection::new(0_u64.into(), 3_u64.into());
        adapter
            .set_spellcheck_decorations(
                session.clone(),
                view,
                vec![SpellcheckDecoration::new(range)],
            )
            .expect("decoration");
        let surface = mounted_surface(&adapter, session, view, block, EditorSurfaceTheme::light())
            .expect("surface");
        let content = surface.content();
        assert_eq!(content.geometry.selection_rectangles(range).len(), 3);
        let first = content.geometry.draw_scalars()[0].bounds;
        assert_eq!(spelling_range_at(&content, first.x, first.y), Some(range));
        assert_eq!(spelling_range_at(&content, 200.0, 80.0), None);
        assert!(
            comment_range_at(&content, first.x, first.y)
                .unwrap()
                .is_collapsed()
        );
        let mut selected = content;
        selected.selection = range;
        assert_eq!(comment_range_at(&selected, first.x, first.y), Some(range));
        assert_eq!(comment_range_at(&selected, 200.0, 80.0), Some(range));
    }

    #[test]
    fn live_comment_anchors_render_and_selected_threads_become_active() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig::default()).expect("adapter");
        let document = DocumentId::from_bytes([44; 16]);
        let block = BlockId::from_bytes([44; 16]);
        let comment = CommentId::from_bytes([45; 16]);
        let range = EditorSelection::new(0_u64.into(), 3_u64.into());
        let mut load = CanonicalDocumentLoad::new(document, "note");
        load.comments = vec![CanonicalComment::new(comment, range, "Comment", block)];
        let session = adapter.open_session(load).expect("session");
        let view = ViewId::from_bytes([46; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(4, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "note",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        assert!(!adapter.comment_decorations(session.clone(), view).unwrap()[0].active());
        adapter
            .set_active_comment_decoration(session.clone(), view, Some(comment))
            .unwrap();
        let surface =
            mounted_surface(&adapter, session, view, block, EditorSurfaceTheme::light()).unwrap();
        assert!(surface.content().comments[0].active());
        let content = surface.content();
        let first = content.geometry.draw_scalars()[0].bounds;
        assert_eq!(
            comment_at(&content, first.x, first.y),
            Some("2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d".to_owned())
        );
        let anchor = comment_hit(&content, first.x, first.y)
            .expect("first scalar is inside the comment")
            .1;
        let rectangles = content.geometry.selection_rectangles(range);
        let expected = rectangles[0];
        let end = rectangles.last().unwrap();
        assert_eq!(
            anchor,
            (
                expected.x,
                expected.y,
                end.x + end.width - expected.x,
                expected.height
            ),
            "comment cards anchor to text geometry, never to the pointer position"
        );
        let second = content.geometry.draw_scalars()[1].bounds;
        assert_eq!(
            comment_hit(&content, second.x, second.y)
                .expect("second scalar is inside the same comment")
                .1,
            anchor,
            "moving within a highlighted comment must keep its anchor fixed"
        );
        assert_eq!(comment_at(&content, 220.0, 80.0), None);
        assert_eq!(
            comment_at(&content, expected.x + expected.width + 30.0, first.y),
            None,
            "blank space beside the comment must not open it"
        );
        assert_eq!(
            comment_at(&content, first.x, expected.y + expected.height + 30.0),
            None,
            "blank space below the comment must not open it"
        );
    }

    #[test]
    fn multiline_note_hit_spans_the_full_intervening_lines() {
        let glyphs = [
            EditorRectangle {
                x: 70.0,
                y: 10.0,
                width: 9.0,
                height: 18.0,
            },
            EditorRectangle {
                x: 100.0,
                y: 50.0,
                width: 9.0,
                height: 18.0,
            },
            EditorRectangle {
                x: 30.0,
                y: 90.0,
                width: 9.0,
                height: 18.0,
            },
        ];
        assert!(comment_line_contains(&glyphs, 280.0, 18.0));
        assert!(comment_line_contains(&glyphs, 280.0, 58.0));
        assert!(comment_line_contains(&glyphs, 5.0, 58.0));
        assert!(comment_line_contains(&glyphs, 5.0, 98.0));
        assert!(!comment_line_contains(&glyphs, 50.0, 18.0));
        assert!(!comment_line_contains(&glyphs, 50.0, 120.0));
    }

    #[test]
    fn prefocused_mounted_surface_initializes_canvas_focus_before_input() {
        let adapter = EditorIcedAdapter::new(EditorIcedConfig {
            layout_metrics: regression_layout_metrics(),
            ..EditorIcedConfig::default()
        })
        .expect("adapter");
        let session = adapter
            .open_session(CanonicalDocumentLoad::new(
                DocumentId::from_bytes([34; 16]),
                "prefocused",
            ))
            .expect("session");
        let view = ViewId::from_bytes([2; 16]);
        let host = adapter
            .create_view_host(parchmint_platform_api::WindowCapability::new(2, 1), view)
            .expect("host");
        adapter
            .attach_view(session.clone(), view, host)
            .expect("mount");
        adapter
            .set_view_presentation(
                session.clone(),
                view,
                crate::MountedViewPresentation {
                    focused: true,
                    pixel_scroll_y: 4.0,
                    viewport: EditorViewport::new(240.0, 100.0).expect("viewport"),
                },
            )
            .expect("pre-focus");
        let block = BlockId::from_bytes([34; 16]);
        adapter
            .cache_visible_blocks(
                session.clone(),
                view,
                [VisibleEditorBlock::new(
                    block,
                    "prefocused",
                    DocumentPosition::default(),
                )],
            )
            .expect("layout");
        let surface = mounted_surface(
            &adapter,
            session.clone(),
            view,
            block,
            EditorSurfaceTheme::light(),
        )
        .expect("surface");
        let element = surface.element();
        let mut simulator =
            Simulator::with_size(deterministic_settings(), Size::new(240.0, 100.0), element);

        // The first snapshot is the initial render contract: it must contain
        // the caret from the mounted presentation, before input is accepted.
        let initial = simulator
            .snapshot(&Theme::Light)
            .expect("initial focused snapshot");
        let surface = EditorSurface {
            content: Arc::new(Mutex::new(SurfaceContent {
                geometry: adapter
                    .geometry(session.clone(), view, block)
                    .expect("initial geometry"),
                selection: adapter
                    .selection(session.clone(), view)
                    .expect("initial selection"),
                focused: true,
                viewport: EditorViewport::new(240.0, 100.0).expect("viewport"),
                theme: EditorSurfaceTheme::light(),
                spellcheck: Vec::new(),
                comments: Vec::new(),
            })),
            paint_background: true,
        };
        assert!(surface.draws_focused_caret(&SurfaceState::default(), &surface.content()));

        assert_tiny_skia_golden(&initial, "prefocused_surface");

        assert_eq!(simulator.typewrite("A"), iced::event::Status::Captured);
        let messages = simulator.into_messages().collect::<Vec<_>>();
        assert_eq!(messages, vec![MountedEditorMessage::InsertText("A".into())]);
    }
}
