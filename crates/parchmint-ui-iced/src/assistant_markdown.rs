//! Local, non-executing Markdown presentation for assistant responses.

use iced::advanced::renderer::Renderer as _;
use iced::advanced::text::{Paragraph as _, Renderer as _};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree},
};
use iced::widget::{column, container, rich_text, row, span, text};
use iced::{Element, Event as IcedEvent, Font, Length, Padding, Rectangle, Size, Vector, font};
use parchmint_assistant_api::AssistantResponse;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, cell::RefCell, rc::Rc};

use crate::design_tokens::{ParchMintTheme, UI_BODY};
use crate::iced_project_surface::ProjectSurfaceMessage;

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RenderWork {
    parses: usize,
    reply_builds: usize,
    selection_shapes: usize,
    selection_resizes: usize,
    stream_snapshots: usize,
    stream_copied_bytes: usize,
}

#[cfg(test)]
thread_local! {
    static WORK: RefCell<RenderWork> = const { RefCell::new(RenderWork {
        parses: 0, reply_builds: 0, selection_shapes: 0, selection_resizes: 0,
        stream_snapshots: 0, stream_copied_bytes: 0,
    }) };
}

#[cfg(test)]
pub(crate) fn parsed_reply_count() -> usize {
    WORK.with_borrow(|work| work.parses)
}

#[derive(Default)]
struct Block {
    runs: Vec<Run>,
    heading: Option<u8>,
    code: bool,
    quote: bool,
    depth: usize,
    marker: Option<String>,
}

#[derive(Clone, Default)]
struct Run {
    text: String,
    strong: bool,
    emphasis: bool,
    code: bool,
    strike: bool,
    link: Option<String>,
}

fn web_link(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then(|| url.to_owned())
}

#[cfg(test)]
fn blocks(response: &AssistantResponse) -> Vec<Block> {
    blocks_from(&response.text, &response.web_citations)
}

fn blocks_from(source: &str, sources: &[parchmint_assistant_api::WebCitation]) -> Vec<Block> {
    #[cfg(test)]
    WORK.with_borrow_mut(|work| work.parses += 1);
    // Most responses have no provider offsets. Avoid allocating an eight-byte
    // index for every source character unless a citation actually needs it.
    let offsets: Vec<_> = if sources
        .iter()
        .any(|source| source.start_index.is_some() && source.end_index.is_some())
    {
        source
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(source.len()))
            .collect()
    } else {
        Vec::new()
    };
    let mut citations: Vec<_> = sources
        .iter()
        .filter_map(|citation| {
            let start = *offsets.get(citation.start_index?)?;
            let end = *offsets.get(citation.end_index?)?;
            (start < end).then_some((start, end, web_link(&citation.url)?))
        })
        .collect();
    citations.sort_by_key(|(start, _, _)| *start);
    let mut result = Vec::new();
    let mut block = Block::default();
    let mut style = Run::default();
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut quote_depth = 0usize;
    let mut strong_depth = 0usize;
    let mut emphasis_depth = 0usize;
    let mut image_depth = 0usize;
    let flush = |block: &mut Block, result: &mut Vec<Block>| {
        if !block.runs.is_empty() {
            let next = Block {
                quote: block.quote,
                depth: block.depth,
                ..Block::default()
            };
            result.push(std::mem::replace(block, next));
        }
    };
    for (event, range) in Parser::new_ext(
        source,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    )
    .into_offset_iter()
    {
        match event {
            Event::Start(Tag::Paragraph) => flush(&mut block, &mut result),
            Event::Start(Tag::Heading { level, .. }) => {
                flush(&mut block, &mut result);
                block.heading = Some(level as u8);
            }
            Event::Start(Tag::CodeBlock(_)) => {
                flush(&mut block, &mut result);
                block.code = true;
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush(&mut block, &mut result);
                quote_depth += 1;
                block.quote = true;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut block, &mut result);
                quote_depth = quote_depth.saturating_sub(1);
                block.quote = quote_depth > 0;
            }
            Event::Start(Tag::List(start)) => {
                flush(&mut block, &mut result);
                lists.push(start);
                block.depth = lists.len();
            }
            Event::Start(Tag::Item) => {
                flush(&mut block, &mut result);
                block.marker = Some(match lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}.");
                        *number = number.saturating_add(1);
                        marker
                    }
                    _ => "•".to_owned(),
                });
            }
            Event::End(TagEnd::List(_)) => {
                flush(&mut block, &mut result);
                lists.pop();
                block.depth = lists.len();
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::CodeBlock
                | TagEnd::Item
                | TagEnd::HtmlBlock,
            ) => {
                flush(&mut block, &mut result);
            }
            Event::Start(Tag::Strong) => {
                strong_depth += 1;
                style.strong = true;
            }
            Event::End(TagEnd::Strong) => {
                strong_depth = strong_depth.saturating_sub(1);
                style.strong = strong_depth > 0;
            }
            Event::Start(Tag::Emphasis) => {
                emphasis_depth += 1;
                style.emphasis = true;
            }
            Event::End(TagEnd::Emphasis) => {
                emphasis_depth = emphasis_depth.saturating_sub(1);
                style.emphasis = emphasis_depth > 0;
            }
            Event::Start(Tag::Strikethrough) => style.strike = true,
            Event::End(TagEnd::Strikethrough) => style.strike = false,
            Event::Start(Tag::Link { dest_url, .. }) => style.link = web_link(&dest_url),
            Event::End(TagEnd::Link) => style.link = None,
            // Images are alt text only. Rendering never fetches external content.
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth = image_depth.saturating_sub(1),
            Event::Text(value) => {
                let mut run = style.clone();
                if image_depth > 0 {
                    run.link = None;
                }
                if run.link.is_some()
                    || block.code
                    || image_depth > 0
                    || source.get(range.clone()) != Some(value.as_ref())
                {
                    run.text = value.into_string();
                    block.runs.push(run);
                } else {
                    // Provider offsets are Unicode scalar indices into the original Markdown.
                    // Split only exact source text events, never formatting delimiters or code.
                    let mut cursor = range.start;
                    for (start, end, url) in &citations {
                        let start = (*start).max(range.start);
                        let end = (*end).min(range.end);
                        if start >= end || start < cursor {
                            continue;
                        }
                        if start > cursor {
                            block.runs.push(Run {
                                text: source[cursor..start].to_owned(),
                                ..run.clone()
                            });
                        }
                        block.runs.push(Run {
                            text: source[start..end].to_owned(),
                            link: Some(url.clone()),
                            ..run.clone()
                        });
                        cursor = end;
                    }
                    if cursor < range.end {
                        block.runs.push(Run {
                            text: source[cursor..range.end].to_owned(),
                            ..run
                        });
                    }
                }
            }
            Event::Code(value) => block.runs.push(Run {
                text: value.into_string(),
                code: true,
                ..style.clone()
            }),
            Event::SoftBreak => block.runs.push(Run {
                text: " ".into(),
                ..style.clone()
            }),
            Event::HardBreak => block.runs.push(Run {
                text: "\n".into(),
                ..style.clone()
            }),
            // Raw HTML remains inert visible text; it is never interpreted as UI.
            Event::Html(value) | Event::InlineHtml(value) => block.runs.push(Run {
                text: value.into_string(),
                ..Run::default()
            }),
            Event::TaskListMarker(checked) => block.runs.push(Run {
                text: if checked { "☑ " } else { "☐ " }.into(),
                ..Run::default()
            }),
            Event::Rule => {
                flush(&mut block, &mut result);
                block.runs.push(Run {
                    text: "—".into(),
                    ..Run::default()
                });
                flush(&mut block, &mut result);
            }
            _ => {}
        }
    }
    flush(&mut block, &mut result);
    result
}

/// Converts the same inert Markdown projection used by chat into supported
/// editor HTML. Untrusted HTML and images stay text; only web links survive.
pub(crate) fn research_html(
    text: &str,
    sources: &[parchmint_assistant_api::WebCitation],
) -> String {
    fn escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\n', "<br>")
    }
    let mut html = String::new();
    let mut lists: Vec<&str> = Vec::new();
    for block in blocks_from(text, sources) {
        let list = block
            .marker
            .as_ref()
            .map(|marker| if marker == "•" { "ul" } else { "ol" });
        let depth = if list.is_some() {
            block.depth.clamp(1, 16)
        } else {
            0
        };
        while lists.len() > depth
            || (lists.len() == depth && list.is_some() && lists.last().copied() != list)
        {
            html.push_str(&format!("</li></{}>", lists.pop().unwrap()));
        }
        let tag = if let Some(list) = list {
            if lists.len() == depth {
                html.push_str("</li><li>");
            }
            while lists.len() < depth {
                html.push_str(&format!("<{list}><li>"));
                lists.push(list);
            }
            "li"
        } else {
            let tag = match block.heading {
                Some(1) => "h1",
                Some(2) => "h2",
                Some(_) => "h3",
                None if block.quote => "blockquote",
                None => "p",
            };
            html.push_str(&format!("<{tag}>"));
            tag
        };
        for run in block.runs {
            let mut value = escape(&run.text);
            if block.code || run.code {
                value = format!("<span data-font-family=\"monospace\">{value}</span>");
            }
            if run.strong {
                value = format!("<strong>{value}</strong>");
            }
            if run.emphasis {
                value = format!("<em>{value}</em>");
            }
            if run.strike {
                value = format!("<s>{value}</s>");
            }
            if let Some(link) = run.link.and_then(|link| web_link(&link)) {
                value = format!("<a href=\"{}\">{value}</a>", escape(&link));
            }
            html.push_str(&value);
        }
        if tag != "li" {
            html.push_str(&format!("</{tag}>"));
        }
    }
    while let Some(list) = lists.pop() {
        html.push_str(&format!("</li></{list}>"));
    }
    html
}

/// Keeps one rendered revision in this mounted widget's tree. Composer edits
/// borrow the saved response and reuse its parsed widgets and shaped text.
pub(crate) fn response_view<'a>(
    response: &'a AssistantResponse,
    theme: ParchMintTheme,
) -> Element<'a, ProjectSurfaceMessage> {
    Element::new(CachedResponse {
        source: ResponseSource::Text(Cow::Borrowed(&response.text)),
        citations: Cow::Borrowed(&response.web_citations),
        theme,
    })
}

/// Snapshot changed worker text once, releasing its lock before parsing/layout.
/// Unchanged composer redraws neither copy nor parse the in-progress response.
pub(crate) fn streaming_view(
    progress: std::sync::Arc<std::sync::Mutex<String>>,
    theme: ParchMintTheme,
) -> Element<'static, ProjectSurfaceMessage> {
    Element::new(CachedResponse {
        source: ResponseSource::Stream(progress),
        citations: Cow::Borrowed(&[]),
        theme,
    })
}

#[cfg(test)]
fn owned_view(source: String, theme: ParchMintTheme) -> Element<'static, ProjectSurfaceMessage> {
    Element::new(CachedResponse {
        source: ResponseSource::Text(Cow::Owned(source)),
        citations: Cow::Borrowed(&[]),
        theme,
    })
}

struct CachedResponse<'a> {
    source: ResponseSource<'a>,
    citations: Cow<'a, [parchmint_assistant_api::WebCitation]>,
    theme: ParchMintTheme,
}

enum ResponseSource<'a> {
    Text(Cow<'a, str>),
    Stream(std::sync::Arc<std::sync::Mutex<String>>),
}

impl ResponseSource<'_> {
    fn changed(&self, previous: Option<&str>) -> Option<Cow<'_, str>> {
        match self {
            Self::Text(text) => {
                (previous != Some(text.as_ref())).then(|| Cow::Borrowed(text.as_ref()))
            }
            Self::Stream(progress) => {
                let text = progress.lock().ok()?;
                if previous == Some(text.as_str()) {
                    return None;
                }
                #[cfg(test)]
                WORK.with_borrow_mut(|work| {
                    work.stream_snapshots += 1;
                    work.stream_copied_bytes += text.len();
                });
                Some(Cow::Owned(text.clone()))
            }
        }
    }
}

struct CachedResponseState {
    source: String,
    citations: Vec<parchmint_assistant_api::WebCitation>,
    theme: ParchMintTheme,
    body: Element<'static, ProjectSurfaceMessage>,
    tree: Tree,
}

impl Widget<ProjectSurfaceMessage, iced::Theme, iced::Renderer> for CachedResponse<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<CachedResponseState>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        let source = self.source.changed(None).unwrap_or_default();
        let body = build_response(&source, &self.citations, self.theme);
        let tree = Tree::new(&body);
        iced::advanced::widget::tree::State::new(CachedResponseState {
            source: source.into_owned(),
            citations: self.citations.to_vec(),
            theme: self.theme,
            body,
            tree,
        })
    }
    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<CachedResponseState>();
        let unchanged_style =
            state.citations.as_slice() == self.citations.as_ref() && state.theme == self.theme;
        if let Some(source) = self
            .source
            .changed(unchanged_style.then_some(state.source.as_str()))
        {
            let body = build_response(&source, &self.citations, self.theme);
            state.tree.diff(&body);
            state.body = body;
            state.source = source.into_owned();
            state.citations = self.citations.to_vec();
            state.theme = self.theme;
        }
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<CachedResponseState>();
        state
            .body
            .as_widget_mut()
            .layout(&mut state.tree, renderer, limits)
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &IcedEvent,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, ProjectSurfaceMessage>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<CachedResponseState>();
        state.body.as_widget_mut().update(
            &mut state.tree,
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<CachedResponseState>();
        state.body.as_widget().draw(
            &state.tree,
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<CachedResponseState>();
        state
            .body
            .as_widget()
            .mouse_interaction(&state.tree, layout, cursor, viewport, renderer)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<CachedResponseState>();
        state
            .body
            .as_widget_mut()
            .operate(&mut state.tree, layout, renderer, operation);
    }
    // The response contains only text, links and decorations, never overlays.
}

fn build_response(
    source: &str,
    citations: &[parchmint_assistant_api::WebCitation],
    theme: ParchMintTheme,
) -> Element<'static, ProjectSurfaceMessage> {
    #[cfg(test)]
    WORK.with_borrow_mut(|work| work.reply_builds += 1);
    let palette = theme.palette();
    let selection = Rc::new(RefCell::new(ResponseSelection::default()));
    let mut plain = String::new();
    let mut content = column![].spacing(8).width(Length::Fill);
    for block in blocks_from(source, citations) {
        let visible_text = block
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>();
        let size = match block.heading {
            Some(1) => 20,
            Some(2) => 18,
            Some(_) => 16,
            None => UI_BODY.size,
        };
        let spans: Rc<[iced::advanced::text::Span<'static, String, Font>]> = block
            .runs
            .into_iter()
            .map(|run| {
                let mut item = span(run.text)
                    .font(Font {
                        family: if block.code || run.code {
                            font::Family::Monospace
                        } else {
                            font::Family::Name(UI_BODY.family)
                        },
                        weight: if run.strong || block.heading.is_some() {
                            font::Weight::Semibold
                        } else {
                            font::Weight::Normal
                        },
                        style: if run.emphasis {
                            font::Style::Italic
                        } else {
                            font::Style::Normal
                        },
                        ..Font::DEFAULT
                    })
                    .strikethrough(run.strike);
                if let Some(url) = run.link {
                    item = item.color(palette.accent).underline(true).link(url);
                }
                item
            })
            .collect::<Vec<_>>()
            .into();
        let body = rich_text(spans.clone())
            .size(u32::from(size))
            .width(Length::Fill)
            .on_link_click(ProjectSurfaceMessage::OpenAssistantSource);
        let mut line = row![].spacing(8).width(Length::Fill);
        if block.quote {
            line = line.push(text("▎").color(palette.secondary_text));
        }
        if !plain.is_empty() {
            plain.push_str("\n\n");
        }
        if let Some(marker) = block.marker {
            plain.push_str(&marker);
            plain.push(' ');
            line = line.push(text(marker).size(u32::from(UI_BODY.size)));
        }
        let offset = plain.len();
        plain.push_str(&visible_text);
        line = line.push(Element::new(TextProjection {
            body: body.into(),
            text: visible_text.into(),
            spans: Some(spans),
            size: f32::from(size),
            offset,
            selection: selection.clone(),
            highlight: palette.selection,
        }));
        let inset = block.depth.saturating_sub(1).min(8) as f32 * 12.0;
        let element = if block.code {
            container(line)
                .padding(8)
                .width(Length::Fill)
                .style(move |_| container::Style {
                    background: Some(palette.sunken.into()),
                    text_color: Some(palette.primary_text),
                    ..container::Style::default()
                })
        } else {
            container(line)
                .padding(Padding::ZERO.left(inset))
                .width(Length::Fill)
        };
        content = content.push(element);
    }
    let plain: Rc<str> = plain.into();
    selection.borrow_mut().text = plain.clone();
    Element::new(TextProjection {
        body: content.into(),
        text: plain,
        spans: None,
        size: 0.0,
        offset: 0,
        selection,
        highlight: palette.selection,
    })
}

/// RichText draws styled spans but does not expose their text to widget operations.
/// Supply the exact visible text and bounds while preserving the child's layout,
/// pointer handling and link interaction; no extra text is drawn or laid out.
struct TextProjection<'a> {
    body: Element<'a, ProjectSurfaceMessage>,
    text: Rc<str>,
    spans: Option<Rc<[iced::advanced::text::Span<'static, String, Font>]>>,
    size: f32,
    offset: usize,
    selection: Rc<RefCell<ResponseSelection>>,
    highlight: iced::Color,
}

type Paragraph = <iced::Renderer as iced::advanced::text::Renderer>::Paragraph;

#[derive(Clone, Default)]
struct ResponseSelection {
    text: Rc<str>,
    anchor: usize,
    head: usize,
    active: bool,
    dragging: bool,
    moved: bool,
    pressed: iced::Point,
}

impl iced::advanced::widget::operation::Focusable for ResponseSelection {
    fn is_focused(&self) -> bool {
        self.active
    }
    fn focus(&mut self) {
        self.active = true;
    }
    fn unfocus(&mut self) {
        self.active = false;
        self.dragging = false;
    }
}

struct ProjectionState {
    paragraph: Paragraph,
    spans: Option<Rc<[iced::advanced::text::Span<'static, String, Font>]>>,
    selection: Rc<RefCell<ResponseSelection>>,
}

struct ParagraphHit {
    paragraph: Paragraph,
    offset: usize,
    length: usize,
}

struct FindResponseHit {
    point: iced::Point,
    nearest: Option<(f32, usize)>,
}

impl Operation for FindResponseHit {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(
        &mut self,
        _: Option<&iced::widget::Id>,
        bounds: Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        let Some(hit) = state.downcast_ref::<ParagraphHit>() else {
            return;
        };
        let x = (self.point.x - bounds.x).clamp(0.0, bounds.width);
        let y = (self.point.y - bounds.y).clamp(0.0, (bounds.height - 0.1).max(0.0));
        let distance = (self.point.x - bounds.x - x).abs() + (self.point.y - bounds.y - y).abs();
        if self.nearest.is_some_and(|(old, _)| old <= distance) {
            return;
        }
        let buffer = hit.paragraph.buffer();
        if let Some(cursor) = buffer.hit(x, y) {
            let preceding = buffer
                .lines
                .iter()
                .take(cursor.line)
                .map(|line| line.text().len() + line.ending().as_str().len())
                .sum::<usize>();
            self.nearest = Some((
                distance,
                hit.offset + (preceding + cursor.index).min(hit.length),
            ));
        }
    }
}

impl Widget<ProjectSurfaceMessage, iced::Theme, iced::Renderer> for TextProjection<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<ProjectionState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(ProjectionState {
            paragraph: Paragraph::default(),
            spans: None,
            selection: self.selection.clone(),
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.body)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<ProjectionState>();
        if self.spans.is_none() && !Rc::ptr_eq(&state.selection, &self.selection) {
            let old = state.selection.borrow();
            if self.text.starts_with(old.text.as_ref()) {
                let mut next = self.selection.borrow_mut();
                *next = old.clone();
                next.text = self.text.clone();
            }
        }
        state.selection = self.selection.clone();
        tree.diff_children(std::slice::from_ref(&self.body));
    }

    fn size(&self) -> Size<Length> {
        self.body.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .body
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        if let Some(spans) = &self.spans {
            let state = tree.state.downcast_mut::<ProjectionState>();
            let settings = iced::advanced::text::Text {
                content: (),
                bounds: Size::new(node.size().width, f32::INFINITY),
                size: iced::Pixels(self.size),
                line_height: Default::default(),
                font: renderer.default_font(),
                align_x: Default::default(),
                align_y: iced::alignment::Vertical::Top,
                shaping: iced::advanced::text::Shaping::Advanced,
                wrapping: Default::default(),
            };
            let same_spans = state
                .spans
                .as_ref()
                .is_some_and(|old| Rc::ptr_eq(old, spans) || old.as_ref() == spans.as_ref());
            match (same_spans, state.paragraph.compare(settings)) {
                (true, iced::advanced::text::Difference::None) => {}
                (true, iced::advanced::text::Difference::Bounds) => {
                    state.paragraph.resize(settings.bounds);
                    #[cfg(test)]
                    WORK.with_borrow_mut(|work| work.selection_resizes += 1);
                }
                _ => {
                    state.paragraph = Paragraph::with_spans(settings.with_content(spans.as_ref()));
                    #[cfg(test)]
                    WORK.with_borrow_mut(|work| work.selection_shapes += 1);
                }
            }
            state.spans = Some(spans.clone());
        }
        node
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &IcedEvent,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, ProjectSurfaceMessage>,
        viewport: &Rectangle,
    ) {
        let mut release_without_link = false;
        if self.spans.is_none() {
            use iced::keyboard::{self, Key, Modifiers, key::Named};
            let point = cursor.position();
            if matches!(
                event,
                IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            ) {
                let inside =
                    point.is_some_and(|p| layout.bounds().contains(p) && viewport.contains(p));
                let mut selected = self.selection.borrow_mut();
                selected.active = inside;
                selected.dragging = false;
                selected.anchor = 0;
                selected.head = 0;
            }
            let pressing = matches!(
                event,
                IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            );
            let moving = matches!(event, IcedEvent::Mouse(mouse::Event::CursorMoved { .. }));
            let releasing = matches!(
                event,
                IcedEvent::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            );
            if let Some(point) = point
                && ((pressing && self.selection.borrow().active)
                    || ((moving || releasing) && self.selection.borrow().dragging))
            {
                let mut hit = FindResponseHit {
                    point,
                    nearest: None,
                };
                self.body.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut hit,
                );
                let mut selected = self.selection.borrow_mut();
                if let Some((_, offset)) = hit.nearest {
                    if pressing {
                        selected.anchor = offset;
                        selected.pressed = point;
                        selected.moved = false;
                        selected.dragging = true;
                    }
                    selected.head = offset;
                    if point.distance(selected.pressed) > 3.0 {
                        selected.moved = true;
                    }
                }
                if releasing {
                    release_without_link = selected.moved;
                    selected.dragging = false;
                }
                shell.request_redraw();
            }
            if let IcedEvent::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) = event {
                let mut selected = self.selection.borrow_mut();
                if selected.active {
                    if *modifiers == Modifiers::COMMAND
                        && let Key::Character(key) = key
                    {
                        if key.eq_ignore_ascii_case("c") {
                            let range = selected.anchor.min(selected.head)
                                ..selected.anchor.max(selected.head);
                            if let Some(text) =
                                selected.text.get(range).filter(|text| !text.is_empty())
                            {
                                clipboard.write(
                                    iced::advanced::clipboard::Kind::Standard,
                                    text.to_owned(),
                                );
                            }
                            shell.capture_event();
                            return;
                        }
                        if key.eq_ignore_ascii_case("a") {
                            selected.anchor = 0;
                            selected.head = selected.text.len();
                            shell.capture_event();
                            shell.request_redraw();
                            return;
                        }
                        if ["x", "v", "z", "y"]
                            .iter()
                            .any(|value| key.eq_ignore_ascii_case(value))
                        {
                            shell.capture_event();
                            return;
                        }
                    }
                    if matches!(key, Key::Named(Named::Escape)) {
                        selected.active = false;
                        selected.anchor = 0;
                        selected.head = 0;
                        shell.request_redraw();
                        shell.capture_event();
                        return;
                    }
                    if matches!(key, Key::Named(Named::Delete | Named::Backspace)) {
                        shell.capture_event();
                        return;
                    }
                }
            }
        }
        self.body.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            if release_without_link {
                mouse::Cursor::Unavailable
            } else {
                cursor
            },
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if self.spans.is_some() {
            let selection = self.selection.borrow();
            let start = selection
                .anchor
                .min(selection.head)
                .saturating_sub(self.offset)
                .min(self.text.len());
            let end = selection
                .anchor
                .max(selection.head)
                .saturating_sub(self.offset)
                .min(self.text.len());
            if selection.active && start < end {
                let paragraph = &tree.state.downcast_ref::<ProjectionState>().paragraph;
                let buffer = paragraph.buffer();
                if let Some(mut from) = buffer.hit(0.0, 0.0) {
                    let mut to = from;
                    let position = |offset: usize| {
                        let prefix = &self.text[..offset];
                        (
                            prefix.bytes().filter(|byte| *byte == b'\n').count(),
                            prefix.rsplit('\n').next().unwrap_or_default().len(),
                        )
                    };
                    (from.line, from.index) = position(start);
                    (to.line, to.index) = position(end);
                    for run in buffer.layout_runs() {
                        if let Some((x, width)) = run.highlight(from, to) {
                            let bounds = Rectangle::new(
                                layout.position() + Vector::new(x, run.line_top),
                                Size::new(width, run.line_height),
                            );
                            if let Some(bounds) = bounds.intersection(viewport) {
                                renderer.fill_quad(
                                    renderer::Quad {
                                        bounds,
                                        ..Default::default()
                                    },
                                    self.highlight,
                                );
                            }
                        }
                    }
                }
            }
        }
        self.body.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        let interaction = self.body.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        );
        if interaction == mouse::Interaction::None && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Text
        } else {
            interaction
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.spans.is_some() {
            operation.text(None, layout.bounds(), &self.text);
            operation.custom(
                None,
                layout.bounds(),
                &mut ParagraphHit {
                    paragraph: tree
                        .state
                        .downcast_ref::<ProjectionState>()
                        .paragraph
                        .clone(),
                    offset: self.offset,
                    length: self.text.len(),
                },
            );
        } else {
            operation.custom(
                None,
                layout.bounds(),
                &mut crate::shortcut_router::ReadOnlyTextFocus(self.selection.borrow().active),
            );
            operation.focusable(None, layout.bounds(), &mut *self.selection.borrow_mut());
        }
        self.body
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, ProjectSurfaceMessage, iced::Theme, iced::Renderer>> {
        self.body.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct TestClipboard(Option<String>);
    impl Clipboard for TestClipboard {
        fn read(&self, _: iced::advanced::clipboard::Kind) -> Option<String> {
            self.0.clone()
        }
        fn write(&mut self, _: iced::advanced::clipboard::Kind, contents: String) {
            self.0 = Some(contents);
        }
    }

    fn command_key(key: &str) -> IcedEvent {
        let mut event =
            iced_test::simulator::press_key(iced::keyboard::Key::Character(key.into()), None);
        if let IcedEvent::Keyboard(iced::keyboard::Event::KeyPressed { modifiers, .. }) = &mut event
        {
            *modifiers = iced::keyboard::Modifiers::COMMAND;
        }
        event
    }

    struct ResponseFixture {
        view: Element<'static, ProjectSurfaceMessage>,
        tree: Tree,
        node: layout::Node,
        renderer: iced::Renderer,
        clipboard: TestClipboard,
        messages: Vec<ProjectSurfaceMessage>,
    }

    impl ResponseFixture {
        fn routed(source: &str) -> Self {
            static BINDINGS: std::sync::OnceLock<parchmint_preferences::Keybindings> =
                std::sync::OnceLock::new();
            let mut fixture = Self::new(source);
            fixture.view = crate::shortcut_router::route(
                fixture.view,
                BINDINGS.get_or_init(parchmint_preferences::Keybindings::new),
                parchmint_preferences::ShortcutScope::Editor,
                false,
                |command| ProjectSurfaceMessage::OpenAssistantSource(format!("command:{command}")),
                |_| ProjectSurfaceMessage::OpenAssistantSource("capture".into()),
            );
            fixture.tree = Tree::new(&fixture.view);
            fixture.node = fixture.view.as_widget_mut().layout(
                &mut fixture.tree,
                &fixture.renderer,
                &layout::Limits::new(Size::ZERO, Size::new(260.0, 800.0)),
            );
            fixture
        }

        fn new(source: &str) -> Self {
            use iced::advanced::renderer::Headless;
            crate::visual_verification::load_test_fonts();
            let settings = crate::visual_verification::visual_settings();
            let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
                settings.default_font,
                settings.default_text_size,
                Some("tiny-skia"),
            ))
            .unwrap();
            let mut view = owned_view(
                source.to_owned(),
                ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light),
            );
            let mut tree = Tree::new(&view);
            let node = view.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(260.0, 800.0)),
            );
            Self {
                view,
                tree,
                node,
                renderer,
                clipboard: TestClipboard::default(),
                messages: Vec::new(),
            }
        }

        fn send(&mut self, event: IcedEvent, point: iced::Point) {
            self.view.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                mouse::Cursor::Available(point),
                &self.renderer,
                &mut self.clipboard,
                &mut Shell::new(&mut self.messages),
                &Rectangle::new(iced::Point::ORIGIN, Size::new(260.0, 800.0)),
            );
        }

        fn drag(&mut self, from: iced::Point, to: iced::Point) {
            self.send(
                IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                from,
            );
            self.send(
                IcedEvent::Mouse(mouse::Event::CursorMoved { position: to }),
                to,
            );
            self.send(
                IcedEvent::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                to,
            );
        }

        fn rebuild(&mut self, source: &str) {
            let view = owned_view(
                source.to_owned(),
                ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light),
            );
            self.replace_view(view);
        }

        fn replace_view(&mut self, mut view: Element<'static, ProjectSurfaceMessage>) {
            self.tree.diff(&view);
            self.node = view.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &layout::Limits::new(Size::ZERO, Size::new(260.0, 800.0)),
            );
            self.view = view;
        }
    }

    #[test]
    fn unchanged_reply_reuses_parse_widgets_and_selection_shape_but_invalidates_changes() {
        WORK.with_borrow_mut(|work| *work = RenderWork::default());
        let source = "Before **café** and a sufficiently long passage to wrap at a narrow width.";
        let mut fixture = ResponseFixture::new(source);
        let cold = WORK.with_borrow(|work| *work);
        assert_eq!(cold.parses, 1);
        assert_eq!(cold.reply_builds, 1);
        assert_eq!(cold.selection_shapes, 1);
        fixture.drag(iced::Point::new(20.0, 8.0), iced::Point::new(100.0, 8.0));
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        let selected = fixture.clipboard.0.clone();
        for _ in 0..64 {
            fixture.rebuild(source);
        }
        assert_eq!(
            WORK.with_borrow(|work| *work),
            cold,
            "unrelated composer edits must not parse or reshape a saved reply"
        );
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(fixture.clipboard.0, selected);

        fixture.node = fixture.view.as_widget_mut().layout(
            &mut fixture.tree,
            &fixture.renderer,
            &layout::Limits::new(Size::ZERO, Size::new(130.0, 800.0)),
        );
        let resized = WORK.with_borrow(|work| *work);
        assert_eq!(resized.parses, cold.parses);
        assert_eq!(resized.selection_shapes, cold.selection_shapes);
        assert!(resized.selection_resizes > cold.selection_resizes);
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0, selected,
            "width changes must preserve byte selection"
        );

        fixture.replace_view(owned_view(
            source.into(),
            ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Dark),
        ));
        let themed = WORK.with_borrow(|work| *work);
        assert_eq!(themed.reply_builds, cold.reply_builds + 1);
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0, selected,
            "theme changes must preserve selection"
        );
        fixture.rebuild("Replacement paragraph.");
        assert_eq!(
            WORK.with_borrow(|work| work.reply_builds),
            themed.reply_builds + 1
        );
        let state = fixture.tree.state.downcast_ref::<CachedResponseState>();
        assert_eq!(
            state.source.as_str(),
            "Replacement paragraph.",
            "the cache retains only its current source revision"
        );
    }

    #[test]
    fn replacing_a_paged_reply_does_not_copy_the_previous_reply_selection() {
        let mut fixture = ResponseFixture::new("Newest reply café.");
        fixture.drag(iced::Point::new(0.0, 8.0), iced::Point::new(259.0, 8.0));
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(fixture.clipboard.0.as_deref(), Some("Newest reply café."));
        fixture.rebuild("Earlier reply from this conversation.");
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("Newest reply café."),
            "a different reply must not inherit the old selection's offsets or focus"
        );
        fixture.drag(iced::Point::new(0.0, 8.0), iced::Point::new(259.0, 790.0));
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("Earlier reply from this conversation.")
        );
    }

    #[test]
    fn live_stream_snapshots_only_changed_text_and_keeps_one_current_revision() {
        let progress =
            std::sync::Arc::new(std::sync::Mutex::new("First café response.".to_owned()));
        let theme = ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light);
        let mut fixture = ResponseFixture::new("initial");
        WORK.with_borrow_mut(|work| *work = RenderWork::default());
        fixture.replace_view(streaming_view(progress.clone(), theme));
        let first = WORK.with_borrow(|work| *work);
        assert_eq!(first.stream_snapshots, 1);
        assert_eq!(first.stream_copied_bytes, "First café response.".len());
        for _ in 0..64 {
            fixture.replace_view(streaming_view(progress.clone(), theme));
        }
        assert_eq!(WORK.with_borrow(|work| *work), first);
        progress.lock().unwrap().push_str(" More detail.");
        fixture.replace_view(streaming_view(progress.clone(), theme));
        let changed = WORK.with_borrow(|work| *work);
        assert_eq!(changed.stream_snapshots, 2);
        assert_eq!(changed.parses, first.parses + 1);
        assert_eq!(
            changed.stream_copied_bytes,
            first.stream_copied_bytes + progress.lock().unwrap().len()
        );
        assert_eq!(
            fixture
                .tree
                .state
                .downcast_ref::<CachedResponseState>()
                .source,
            "First café response. More detail."
        );
        fixture.send(
            IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Point::new(10.0, 8.0),
        );
        fixture.send(command_key("a"), iced::Point::ORIGIN);
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("First café response. More detail.")
        );
    }

    #[test]
    fn citation_metadata_invalidates_cached_links_and_replaced_streams_do_not_accumulate() {
        let mut fixture = ResponseFixture::new("Source");
        for (index, url) in ["https://first.example", "https://second.example"]
            .into_iter()
            .enumerate()
        {
            fixture.replace_view(Element::new(CachedResponse {
                source: ResponseSource::Text(Cow::Owned("Source".into())),
                citations: Cow::Owned(vec![parchmint_assistant_api::WebCitation {
                    url: url.into(),
                    title: "Source".into(),
                    start_index: Some(0),
                    end_index: Some(6),
                }]),
                theme: ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light),
            }));
            let point = iced::Point::new(10.0, 8.0);
            fixture.send(
                IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                point,
            );
            fixture.send(
                IcedEvent::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                point,
            );
            assert!(
                matches!(&fixture.messages[index], ProjectSurfaceMessage::OpenAssistantSource(actual) if actual == url)
            );
        }
        for length in 1..64 {
            let text = "stream".repeat(length);
            fixture.rebuild(&text);
            let state = fixture.tree.state.downcast_ref::<CachedResponseState>();
            assert_eq!(state.source.len(), text.len());
            assert!(state.citations.is_empty());
            let projection = state.tree.state.downcast_ref::<ProjectionState>();
            assert_eq!(projection.selection.borrow().text.len(), text.len());
        }
        fixture.rebuild("Done.");
        let state = fixture.tree.state.downcast_ref::<CachedResponseState>();
        assert_eq!(state.source.len(), 5);
        assert_eq!(
            state
                .tree
                .state
                .downcast_ref::<ProjectionState>()
                .selection
                .borrow()
                .text
                .len(),
            5
        );
    }

    /// Reports software-renderer construction/layout work, not native input latency
    /// or RSS. Run in release, with no compilation or other benchmarks in parallel.
    #[test]
    #[ignore = "opt-in assistant rendering benchmark"]
    fn assistant_response_rendering_performance() {
        use std::time::Instant;
        #[derive(Default)]
        struct TextFootprint {
            replies: usize,
            source_capacity: usize,
            plain: usize,
            spans: usize,
            selection_buffer: usize,
        }
        fn footprint(
            tree: &Tree,
            seen: &mut std::collections::BTreeSet<usize>,
            out: &mut TextFootprint,
        ) {
            if tree.tag == iced::advanced::widget::tree::Tag::of::<CachedResponseState>() {
                let state = tree.state.downcast_ref::<CachedResponseState>();
                out.replies += 1;
                out.source_capacity += state.source.capacity();
                footprint(&state.tree, seen, out);
            } else {
                if tree.tag == iced::advanced::widget::tree::Tag::of::<ProjectionState>() {
                    let state = tree.state.downcast_ref::<ProjectionState>();
                    if seen.insert(Rc::as_ptr(&state.selection) as usize) {
                        out.plain += state.selection.borrow().text.len();
                    }
                    if let Some(spans) = &state.spans {
                        out.spans += spans.iter().map(|span| span.text.len()).sum::<usize>();
                        out.selection_buffer += state
                            .paragraph
                            .buffer()
                            .lines
                            .iter()
                            .map(|line| line.text().len() + line.ending().as_str().len())
                            .sum::<usize>();
                    }
                }
                for child in &tree.children {
                    footprint(child, seen, out);
                }
            }
        }
        let fixture = ResponseFixture::new("Warm the renderer.");
        let renderer = fixture.renderer;
        let theme = ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light);
        let limits = layout::Limits::new(Size::ZERO, Size::new(320.0, f32::INFINITY));
        for replies in [1, 20, 100] {
            let responses = (0..replies).map(|index| response(&format!(
                "## Harbor finding {index}\n\n{}\n\n- **Inspect the lamp.**\n- Record *weather conditions*.\n\n[Source](https://example.com)",
                "The harbor keeper records café visits, tide patterns and safe approaches. ".repeat(24)
            ))).collect::<Vec<_>>();
            let view = || -> Element<'_, ProjectSurfaceMessage> {
                column(
                    responses
                        .iter()
                        .map(|response| response_view(response, theme)),
                )
                .spacing(12)
                .into()
            };
            WORK.with_borrow_mut(|work| *work = RenderWork::default());
            let start = Instant::now();
            let mut current = view();
            let mut tree = Tree::new(&current);
            let construction = start.elapsed();
            let start = Instant::now();
            let _ = current
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let cold_layout = start.elapsed();
            let cold = WORK.with_borrow(|work| *work);
            let mut warm_construction = std::time::Duration::ZERO;
            let mut warm_layout = std::time::Duration::ZERO;
            for _ in 0..25 {
                let start = Instant::now();
                let mut next = view();
                tree.diff(&next);
                warm_construction += start.elapsed();
                let start = Instant::now();
                let _ = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
                warm_layout += start.elapsed();
            }
            let warm = WORK.with_borrow(|work| *work);
            assert_eq!(
                warm, cold,
                "25 unchanged history rebuilds must do no additional parsing or selection shaping"
            );
            let source_bytes = responses
                .iter()
                .map(|response| response.text.len())
                .sum::<usize>();
            let mut retained = TextFootprint::default();
            footprint(&tree, &mut Default::default(), &mut retained);
            assert_eq!(retained.replies, replies);
            // Text payload estimate: current key, shared clipboard text, shared
            // spans, per-block projection, RichText's span cache/draw buffer,
            // and our selection buffer. Excludes glyph/font/widget allocations,
            // capacity slack and citation URL/title strings; this is not RSS.
            let text_payload_estimate = retained.source_capacity
                + retained.plain
                + 4 * retained.spans
                + retained.selection_buffer;
            eprintln!(
                "assistant_render replies={replies} source_bytes={source_bytes} current_source_cache_bytes={} text_payload_estimate_bytes={text_payload_estimate} cold_construct_ms={:.3} cold_layout_ms={:.3} warm25_construct_ms={:.3} warm25_layout_ms={:.3} cold_work={cold:?} warm_work={warm:?}",
                retained.source_capacity,
                construction.as_secs_f64() * 1000.0,
                cold_layout.as_secs_f64() * 1000.0,
                warm_construction.as_secs_f64() * 1000.0,
                warm_layout.as_secs_f64() * 1000.0
            );
        }
    }

    #[test]
    fn response_focus_guards_manuscript_shortcuts_without_selecting_all_on_first_drag() {
        let plain = "Before café after with a final word.";
        let mut fixture = ResponseFixture::routed("**Before** café after with a final word.");
        fixture.send(command_key("b"), iced::Point::ORIGIN);
        assert!(fixture.messages.iter().any(|message| matches!(message,
            ProjectSurfaceMessage::OpenAssistantSource(command) if command == "command:format.bold")),
            "the same wrapper must dispatch manuscript formatting when response text is not focused");
        fixture.messages.clear();
        let from = iced::Point::new(60.0, 8.0);
        let to = iced::Point::new(140.0, 8.0);
        let mut offsets = Vec::new();
        for point in [from, to] {
            let mut hit = FindResponseHit {
                point,
                nearest: None,
            };
            fixture.view.as_widget_mut().operate(
                &mut fixture.tree,
                Layout::new(&fixture.node),
                &fixture.renderer,
                &mut hit,
            );
            offsets.push(hit.nearest.unwrap().1);
        }
        assert!(offsets[0] > 0 && offsets[0] < offsets[1] && offsets[1] < plain.len());
        fixture.drag(from, to);
        for key in ["b", "i", "z", "y", "x", "v"] {
            fixture.send(command_key(key), to);
        }
        fixture.send(command_key("c"), to);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some(&plain[offsets[0]..offsets[1]]),
            "first drag retains its actual anchor and editing shortcuts preserve copied text"
        );
        assert!(
            fixture.messages.is_empty(),
            "response focus must not dispatch manuscript edits or formatting"
        );
        fixture.send(
            IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Point::new(400.0, 400.0),
        );
        fixture.send(command_key("b"), iced::Point::ORIGIN);
        assert!(fixture.messages.iter().any(|message| matches!(message,
            ProjectSurfaceMessage::OpenAssistantSource(command) if command == "command:format.bold")),
            "outside click releases the read-only shortcut guard");
    }

    #[test]
    fn dragging_across_formatted_blocks_copies_rendered_unicode_text_and_never_opens_links() {
        let mut fixture = ResponseFixture::new(
            "# Beacon é\n\nBefore [café](https://example.com) after.\n\nSecond **paragraph**.",
        );
        fixture.drag(iced::Point::new(0.0, 8.0), iced::Point::new(259.0, 790.0));
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("Beacon é\n\nBefore café after.\n\nSecond paragraph.")
        );
        assert!(
            fixture.messages.is_empty(),
            "drag selection must not activate links"
        );
        fixture.rebuild("# Beacon é\n\nBefore [café](https://example.com) after.\n\nSecond **paragraph**. More streamed text.");
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("Beacon é\n\nBefore café after.\n\nSecond paragraph."),
            "streaming keeps the existing selection stable"
        );
        // Exercise real highlight drawing with shaped Unicode and multiple blocks.
        fixture.view.as_widget().draw(
            &fixture.tree,
            &mut fixture.renderer,
            &iced::Theme::Light,
            &renderer::Style::default(),
            Layout::new(&fixture.node),
            mouse::Cursor::Unavailable,
            &Rectangle::new(iced::Point::ORIGIN, Size::new(260.0, 800.0)),
        );
        fixture.send(
            IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Point::new(400.0, 400.0),
        );
        fixture.clipboard.0 = Some("outside clipboard".into());
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("outside clipboard"),
            "clicking outside releases response selection"
        );
    }

    #[test]
    fn link_drag_selects_text_but_click_opens_and_select_all_keeps_list_markers() {
        let mut fixture = ResponseFixture::new(
            "[A long café source](https://example.com)\n\n- First item\n- Second item",
        );
        fixture.drag(iced::Point::new(0.0, 8.0), iced::Point::new(100.0, 8.0));
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert!(fixture.clipboard.0.as_deref().is_some_and(
            |text| text.starts_with("A long") && text.len() < "A long café source".len()
        ));
        assert!(fixture.messages.is_empty());
        fixture.send(command_key("a"), iced::Point::ORIGIN);
        fixture.send(command_key("c"), iced::Point::ORIGIN);
        assert_eq!(
            fixture.clipboard.0.as_deref(),
            Some("A long café source\n\n• First item\n\n• Second item")
        );
        let point = iced::Point::new(12.0, 8.0);
        fixture.send(
            IcedEvent::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            point,
        );
        fixture.send(
            IcedEvent::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            point,
        );
        assert!(fixture.messages.iter().any(|message| matches!(message, ProjectSurfaceMessage::OpenAssistantSource(url) if url == "https://example.com")));
    }

    fn response(text: &str) -> AssistantResponse {
        AssistantResponse {
            text: text.into(),
            project_citations: Vec::new(),
            unverified_project_citations: Vec::new(),
            web_citations: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
        }
    }

    #[test]
    fn rendered_markdown_exposes_visible_heading_and_styled_paragraph_text() {
        let answer = response(
            "# Beacon research\n\nThe **harbor keeper** records *weather conditions*.\n\n- Inspect the lamp.",
        );
        let mut simulator = iced_test::Simulator::with_size(
            iced::Settings::default(),
            Size::new(300.0, 500.0),
            response_view(
                &answer,
                ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light),
            ),
        );
        assert!(simulator.find("Beacon research").is_ok());
        assert!(
            simulator
                .find("The harbor keeper records weather conditions.")
                .is_ok()
        );
        assert!(simulator.find("Inspect the lamp.").is_ok());
        assert!(simulator.find("# Beacon research").is_err());
        assert!(simulator.find("**harbor keeper**").is_err());
    }

    #[test]
    fn provisional_plain_text_is_queryable_and_links_still_receive_clicks() {
        let theme = ParchMintTheme::new(parchmint_preferences::ResolvedAppearance::Light);
        let mut simulator = iced_test::Simulator::with_size(
            iced::Settings::default(),
            Size::new(300.0, 200.0),
            owned_view("Unfinished stream".into(), theme),
        );
        assert!(simulator.find("Unfinished stream").is_ok());
        let mut simulator = iced_test::Simulator::with_size(
            iced::Settings::default(),
            Size::new(300.0, 200.0),
            owned_view("[Source](https://example.com/source)".into(), theme),
        );
        let bounds = simulator.find("Source").unwrap().bounds();
        simulator.point_at(iced::Point::new(bounds.x + 10.0, bounds.y + 8.0));
        simulator.simulate(iced_test::simulator::click());
        assert!(simulator.into_messages().any(|message| matches!(message,
            ProjectSurfaceMessage::OpenAssistantSource(url) if url == "https://example.com/source")));
    }

    #[test]
    fn renders_nested_styles_lists_quotes_and_literal_code() {
        let parsed = blocks(&response(
            "## Findings\n\n- **Strong and *emphasized***\n- Second\n\n> A quote\n\n```rust\n**literal**\n```",
        ));
        assert_eq!(parsed[0].heading, Some(2));
        assert_eq!(parsed[1].marker.as_deref(), Some("•"));
        assert!(parsed[1].runs.iter().any(|run| run.strong && run.emphasis));
        assert_eq!(parsed[2].marker.as_deref(), Some("•"));
        assert!(parsed[3].quote);
        assert!(parsed[4].code);
        assert_eq!(parsed[4].runs[0].text, "**literal**\n");
    }

    #[test]
    fn links_are_web_only_and_images_are_inert_alt_text() {
        let parsed = blocks(&response(
            "[safe](https://example.com) [unsafe](file:///secret) ![picture](https://example.com/image.png) <script>danger()</script>",
        ));
        let runs: Vec<_> = parsed.iter().flat_map(|block| &block.runs).collect();
        assert_eq!(runs.iter().filter(|run| run.link.is_some()).count(), 1);
        assert!(
            runs.iter()
                .any(|run| run.text == "picture" && run.link.is_none())
        );
        assert!(runs.iter().any(|run| run.text.contains("<script>")));
    }

    #[test]
    fn provider_citations_keep_unicode_offsets_across_markdown_styles() {
        let mut answer = response("é **猫** and 🐈");
        answer
            .web_citations
            .push(parchmint_assistant_api::WebCitation {
                url: "https://example.com/source".into(),
                title: "Source".into(),
                start_index: Some(4),
                end_index: Some(5),
            });
        let parsed = blocks(&answer);
        let linked = parsed[0]
            .runs
            .iter()
            .find(|run| run.link.is_some())
            .unwrap();
        assert_eq!(linked.text, "猫");
        assert!(linked.strong);
    }
}
