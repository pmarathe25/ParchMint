//! Stable identity for heterogeneous transcript rows, including replacements.

use crate::iced_project_surface::ProjectSurfaceMessage;
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use iced::{Element, Event, Length, Rectangle, Size, Vector};
use std::{collections::HashMap, hash::Hash};

pub(crate) struct Items<'a, Key> {
    keys: Vec<Key>,
    children: Vec<Element<'a, ProjectSurfaceMessage>>,
}

impl<'a, Key: Copy + Eq + Hash + 'static> Items<'a, Key> {
    pub(crate) fn new() -> Self {
        Self {
            keys: Vec::new(),
            children: Vec::new(),
        }
    }
    pub(crate) fn push(
        mut self,
        key: Key,
        child: impl Into<Element<'a, ProjectSurfaceMessage>>,
    ) -> Self {
        self.keys.push(key);
        self.children.push(child.into());
        self
    }
}

impl<'a, Key: Copy + Eq + Hash + 'static> From<Items<'a, Key>>
    for Element<'a, ProjectSurfaceMessage>
{
    fn from(items: Items<'a, Key>) -> Self {
        Element::new(StableItems {
            keys: items.keys,
            body: iced::widget::column(items.children).spacing(12).into(),
        })
    }
}

struct StableItems<'a, Key> {
    keys: Vec<Key>,
    body: Element<'a, ProjectSurfaceMessage>,
}

struct Keys<Key>(Vec<Key>);

impl<Key: Copy + Eq + Hash + 'static> Widget<ProjectSurfaceMessage, iced::Theme, iced::Renderer>
    for StableItems<'_, Key>
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Keys<Key>>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(Keys(self.keys.clone()))
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.body)]
    }
    fn diff(&self, tree: &mut Tree) {
        let keys = &mut tree.state.downcast_mut::<Keys<Key>>().0;
        if *keys != self.keys {
            let mut previous: HashMap<_, _> = std::mem::take(keys)
                .into_iter()
                .zip(std::mem::take(&mut tree.children[0].children))
                .collect();
            tree.children[0].children = self
                .keys
                .iter()
                .map(|key| previous.remove(key).unwrap_or_else(Tree::empty))
                .collect();
            keys.clone_from(&self.keys);
        }
        // Tree::diff checks widget tags as well as keys. Pending text, status,
        // action rows and completed replies may change simultaneously.
        tree.children[0].diff(&self.body);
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
        self.body
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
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
