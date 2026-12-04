//! Lazily reveal local conversation replies in response to deliberate scrolling.

mod items;
pub(crate) use items::Items;

use crate::{
    iced_project_surface::ProjectSurfaceMessage,
    project_workspace::{AssistantThread, ProjectMessage},
};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use iced::widget::{container, scrollable};
use iced::{Element, Event, Length, Rectangle, Size, Vector};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

const NEAR_TOP: f32 = 96.0;
const GESTURE_GAP: Duration = Duration::from_millis(300);
const MOMENTUM_WINDOW: Duration = Duration::from_millis(600);
const LATEST_SLOP: f32 = 24.0;

#[derive(Clone, Copy)]
struct Sample {
    offset: f32,
    maximum: f32,
    width: f32,
    height: f32,
    limit: usize,
}

impl Sample {
    fn from_viewport(viewport: scrollable::Viewport, limit: usize) -> Self {
        Self {
            // anchor_bottom measures offsets from the end: zero is the newest reply.
            offset: viewport.absolute_offset().y,
            maximum: (viewport.content_bounds().height - viewport.bounds().height).max(0.0),
            width: viewport.bounds().width,
            height: viewport.bounds().height,
            limit,
        }
    }
    fn near_top(self) -> bool {
        self.maximum > 0.0 && self.maximum - self.offset <= NEAR_TOP
    }
    fn same_geometry(self, other: Self) -> bool {
        self.maximum == other.maximum
            && self.width == other.width
            && self.height == other.height
            && self.limit == other.limit
    }
}

#[derive(Clone, Default)]
struct Gate {
    sample: Option<Sample>,
    last_input: Option<Instant>,
    upward: bool,
    active: bool,
    loaded: bool,
    dragging: bool,
    momentum: bool,
    reported_away: Option<bool>,
}

impl Gate {
    fn input(&mut self, now: Instant, upward: bool) {
        if self
            .last_input
            .is_none_or(|last| now.saturating_duration_since(last) >= GESTURE_GAP)
        {
            self.loaded = false;
        }
        self.last_input = Some(now);
        self.upward = upward;
        self.active = upward;
        self.momentum = true;
    }

    fn observe(&mut self, sample: Sample, has_earlier: bool) -> bool {
        let moved_up = self.sample.map_or(sample.offset > 0.0, |previous| {
            sample.same_geometry(previous) && sample.offset > previous.offset + 0.1
        });
        self.sample = Some(sample);
        if moved_up && self.ready(sample.limit, has_earlier) {
            self.loaded = true;
            true
        } else {
            false
        }
    }

    fn ready(&self, limit: usize, has_earlier: bool) -> bool {
        has_earlier
            && self.active
            && !self.loaded
            && self
                .sample
                .is_some_and(|sample| sample.limit == limit && sample.near_top())
    }
}

pub(crate) fn view<'a>(
    history: Element<'a, ProjectSurfaceMessage>,
    thread: Option<&AssistantThread>,
) -> Element<'a, ProjectSurfaceMessage> {
    let conversation_id = thread.map(|thread| thread.id.clone()).unwrap_or_default();
    let limit = thread.map_or(20, |thread| thread.presentation_turn_limit.max(20));
    let has_earlier = thread.is_some_and(|thread| thread.visible_turn_start() > 0);
    let scroll_request = thread.map_or(0, |thread| thread.history_scroll_request);
    let away = thread.is_some_and(|thread| thread.history_away_from_latest);
    let start = thread.map_or(0, AssistantThread::visible_turn_start);
    let tail = thread.map(|thread| {
        (
            thread.turns.len(),
            thread.pending.as_ref().map(|pending| pending.id),
        )
    });
    let gate = Rc::new(RefCell::new(Gate::default()));
    let callback_gate = gate.clone();
    let callback_id = conversation_id.clone();
    let body = crate::scroll_gate::drop_none(
        scrollable(
            container(history.map(Some))
                .width(Length::Fill)
                .padding(iced::Padding::ZERO.right(12)),
        )
        .id(crate::HarnessTarget::AssistantHistory.id())
        .anchor_bottom()
        .height(Length::Fill)
        .on_scroll(move |viewport| {
            callback_gate
                .borrow_mut()
                .observe(Sample::from_viewport(viewport, limit), has_earlier)
                .then(|| earlier(&callback_id, limit, scroll_request))
        }),
    );
    Element::new(HistoryScroll {
        body,
        conversation_id,
        limit,
        has_earlier,
        gate,
        scroll_request,
        away,
        start,
        tail,
    })
}

fn earlier(
    conversation_id: &str,
    rendered_limit: usize,
    scroll_request: u64,
) -> ProjectSurfaceMessage {
    ProjectSurfaceMessage::Project(ProjectMessage::ScrollEarlierAssistantTurns {
        conversation_id: conversation_id.into(),
        rendered_limit,
        scroll_request,
    })
}

struct HistoryScroll<'a> {
    body: Element<'a, ProjectSurfaceMessage>,
    conversation_id: String,
    limit: usize,
    has_earlier: bool,
    gate: Rc<RefCell<Gate>>,
    scroll_request: u64,
    away: bool,
    start: usize,
    tail: Option<(usize, Option<u64>)>,
}

struct State {
    conversation_id: String,
    gate: Rc<RefCell<Gate>>,
    scroll_request: u64,
    start: usize,
    tail: Option<(usize, Option<u64>)>,
    reset: bool,
}

impl Widget<ProjectSurfaceMessage, iced::Theme, iced::Renderer> for HistoryScroll<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State {
            conversation_id: self.conversation_id.clone(),
            gate: self.gate.clone(),
            scroll_request: self.scroll_request,
            start: self.start,
            tail: self.tail,
            reset: false,
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.body)]
    }
    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        let same_conversation = state.conversation_id == self.conversation_id;
        state.reset |= same_conversation && state.scroll_request != self.scroll_request;
        state.scroll_request = self.scroll_request;
        if same_conversation && !Rc::ptr_eq(&state.gate, &self.gate) {
            *self.gate.borrow_mut() = state.gate.borrow().clone();
        }
        state.conversation_id = self.conversation_id.clone();
        state.gate = self.gate.clone();
        if same_conversation {
            tree.diff_children(std::slice::from_ref(&self.body));
        } else {
            // A different chat starts at its newest reply and cannot inherit
            // a scrollbar notification or in-flight wheel gesture from this one.
            tree.children = vec![Tree::new(&self.body)];
            state.reset = false;
            state.start = self.start;
            state.tail = self.tail;
        }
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
        let state = tree.state.downcast_mut::<State>();
        {
            // Streaming can relayout from its mailbox without a new app view.
            // Compare against the last layout, not intermediate view diffs.
            let preserve = state.start == self.start
                && (state.tail != self.tail
                    || self.tail.is_some_and(|(_, pending)| pending.is_some()));
            let mut reposition = Reposition {
                prior: self.gate.borrow().sample,
                reset: state.reset,
                preserve,
                limit: self.limit,
                done: false,
                result: None,
                adjusted: false,
            };
            self.body.as_widget_mut().operate(
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
                &mut reposition,
            );
            if let Some(sample) = reposition.result {
                let mut gate = self.gate.borrow_mut();
                if state.reset {
                    *gate = Gate::default();
                }
                gate.sample = Some(sample);
                if reposition.adjusted {
                    gate.active = false;
                    gate.momentum = false;
                }
            }
            state.reset = false;
            state.start = self.start;
            state.tail = self.tail;
        }
        node
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, ProjectSurfaceMessage>,
        viewport: &Rectangle,
    ) {
        let now = Instant::now();
        let raw_upward_wheel = {
            let mut gate = self.gate.borrow_mut();
            gate.active = gate.momentum
                && gate.upward
                && gate
                    .last_input
                    .is_some_and(|last| now.saturating_duration_since(last) < MOMENTUM_WINDOW);
            match event {
                Event::Mouse(mouse::Event::WheelScrolled { delta })
                    if cursor.is_over(layout.bounds()) =>
                {
                    let y = match delta {
                        mouse::ScrollDelta::Lines { y, .. }
                        | mouse::ScrollDelta::Pixels { y, .. } => *y,
                    };
                    gate.input(now, y > 0.0);
                    y > 0.0
                }
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    if cursor.is_over(layout.bounds()) =>
                {
                    gate.dragging = true;
                    gate.loaded = false;
                    gate.input(now, true);
                    gate.momentum = false;
                    false
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if gate.dragging => {
                    gate.input(now, true);
                    gate.momentum = false;
                    false
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    gate.dragging = false;
                    gate.active = false;
                    false
                }
                Event::Mouse(mouse::Event::CursorLeft)
                | Event::Window(iced::window::Event::Unfocused | iced::window::Event::Resized(_)) =>
                {
                    gate.dragging = false;
                    gate.active = false;
                    gate.last_input = None;
                    false
                }
                _ => false,
            }
        };
        self.body.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        // At the exact top Iced suppresses redundant viewport callbacks. A new
        // upward gesture may still request one page, never a resize or redraw.
        let mut gate = self.gate.borrow_mut();
        if raw_upward_wheel && gate.ready(self.limit, self.has_earlier) {
            gate.loaded = true;
            shell.publish(earlier(
                &self.conversation_id,
                self.limit,
                self.scroll_request,
            ));
        }
        let away = gate
            .sample
            .is_some_and(|sample| sample.offset > LATEST_SLOP);
        if away != self.away && gate.reported_away != Some(away) {
            gate.reported_away = Some(away);
            shell.publish(ProjectSurfaceMessage::Project(
                ProjectMessage::SetAssistantHistoryAway {
                    conversation_id: self.conversation_id.clone(),
                    scroll_request: self.scroll_request,
                    away,
                },
            ));
        }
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
        self.body.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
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

/// A local operation avoids resetting cached reply trees or scrolling another window.
struct Reposition {
    prior: Option<Sample>,
    reset: bool,
    preserve: bool,
    limit: usize,
    done: bool,
    result: Option<Sample>,
    adjusted: bool,
}

impl Operation for Reposition {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.done {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&iced::advanced::widget::Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if id != Some(&crate::HarnessTarget::AssistantHistory.id()) {
            return;
        }
        self.done = true;
        let maximum = (content.height - bounds.height).max(0.0);
        let offset = if self.reset {
            Some(0.0)
        } else {
            self.prior
                .filter(|sample| {
                    self.preserve
                        && sample.offset > LATEST_SLOP
                        && sample.width == bounds.width
                        && sample.height == bounds.height
                })
                .map(|sample| (sample.offset + maximum - sample.maximum).clamp(0.0, maximum))
        };
        let actual = (maximum - translation.y).clamp(0.0, maximum);
        let offset = offset.unwrap_or(actual);
        if self.reset || (offset - actual).abs() > 0.1 {
            state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            });
            self.adjusted = true;
        }
        self.result = Some(Sample {
            offset,
            maximum,
            width: bounds.width,
            height: bounds.height,
            limit: self.limit,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct ScrollProbe {
        offset: Option<f32>,
        calls: usize,
    }
    impl iced::advanced::widget::operation::Scrollable for ScrollProbe {
        fn scroll_to(&mut self, offset: iced::widget::scrollable::AbsoluteOffset<Option<f32>>) {
            self.offset = offset.y;
            self.calls += 1;
        }
        fn snap_to(&mut self, _: iced::widget::scrollable::RelativeOffset<Option<f32>>) {
            unreachable!()
        }
        fn scroll_by(
            &mut self,
            _: iced::widget::scrollable::AbsoluteOffset,
            _: Rectangle,
            _: Rectangle,
        ) {
            unreachable!()
        }
    }

    #[test]
    fn growing_output_preserves_the_reading_position_without_interrupting_unchanged_scroll() {
        let prior = sample(400.0, 1000.0, 20);
        let mut operation = Reposition {
            prior: Some(prior),
            reset: false,
            preserve: true,
            limit: 20,
            done: false,
            result: None,
            adjusted: false,
        };
        let bounds = Rectangle::new(iced::Point::ORIGIN, Size::new(320.0, 500.0));
        let mut probe = ScrollProbe::default();
        operation.scrollable(
            Some(&crate::HarnessTarget::AssistantHistory.id()),
            bounds,
            Rectangle::new(iced::Point::ORIGIN, Size::new(320.0, 2000.0)),
            Vector::new(0.0, 1100.0),
            &mut probe,
        );
        assert_eq!(probe.offset, Some(900.0));
        let now = operation.result.unwrap();
        assert_eq!(
            prior.maximum - prior.offset,
            now.maximum - now.offset,
            "the same text must stay at the same viewport position as output grows below it"
        );

        operation.prior = Some(now);
        operation.adjusted = false;
        operation.scrollable(
            Some(&crate::HarnessTarget::AssistantHistory.id()),
            bounds,
            Rectangle::new(iced::Point::ORIGIN, Size::new(320.0, 2000.0)),
            Vector::new(0.0, 600.0),
            &mut probe,
        );
        assert_eq!(
            probe.calls, 1,
            "unchanged layouts must not interrupt wheel or scrollbar input"
        );

        operation.scrollable(
            Some(&crate::HarnessTarget::AssistantHistory.id()),
            bounds,
            bounds,
            Vector::ZERO,
            &mut probe,
        );
        assert_eq!(
            operation.result.unwrap().offset,
            0.0,
            "a resized viewport that fits all text must clear the stale away-from-latest state"
        );
        operation.reset = true;
        operation.scrollable(
            Some(&crate::HarnessTarget::AssistantHistory.id()),
            bounds,
            Rectangle::new(iced::Point::ORIGIN, Size::new(320.0, 2000.0)),
            Vector::new(0.0, 600.0),
            &mut probe,
        );
        assert_eq!(probe.offset, Some(0.0));
    }
    fn sample(offset: f32, maximum: f32, limit: usize) -> Sample {
        Sample {
            offset,
            maximum,
            limit,
            width: 320.0,
            height: 500.0,
        }
    }
    #[test]
    fn opening_resizing_and_prepend_do_not_load_without_a_new_upward_gesture() {
        let now = Instant::now();
        let mut gate = Gate::default();
        assert!(!gate.observe(sample(0.0, 2000.0, 20), true));
        assert!(!gate.observe(sample(0.0, 20.0, 20), true));
        assert!(!gate.observe(sample(0.0, 2000.0, 20), true));
        gate.input(now, true);
        assert!(gate.observe(sample(1950.0, 2000.0, 20), true));
        assert!(!gate.observe(sample(2000.0, 2000.0, 20), true));
        assert!(!gate.observe(sample(2000.0, 4000.0, 40), true));
        gate.input(now + Duration::from_millis(40), true);
        assert!(
            !gate.observe(sample(4000.0, 4000.0, 40), true),
            "one page per wheel burst, including inertia"
        );
        gate.input(now + GESTURE_GAP + Duration::from_millis(41), true);
        assert!(
            gate.ready(40, true),
            "fresh upward input at the exact top can load the next page"
        );
        assert!(
            !gate.ready(20, true),
            "old viewport generations cannot load another batch"
        );
        assert!(!gate.ready(40, false));
    }
}
