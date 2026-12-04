//! Deterministic presentation state for project-facing workspace views.
//!
//! Service crates remain responsible for project mutation, History, search,
//! export, preferences, and persistence. This module validates UI intent,
//! retains temporary view state, and emits effects for the integration layer.

use parchmint_domain::decode_stable_id as stable_id_bytes;
use parchmint_domain::encode_stable_id as stable_id_string;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    rc::Rc,
};

use iced::widget::text_editor;
#[cfg(feature = "diagnostics")]
use parchmint_diagnostics::{self as diagnostics, Level as DiagnosticLevel};
use parchmint_domain::{
    MetadataApplicability as DomainMetadataApplicability, MetadataFieldDefinition, MetadataFieldId,
    MetadataTextKind as DomainMetadataTextKind, NodeKind, Project, ProjectExportSetting,
    ProjectExportSettings, ProjectSection, StyleCatalog, StyleDefinition, StyleId, StyleProperties,
    StyleRole,
};
use parchmint_editor_api::{CanonicalDocumentLoad, SemanticDocument};
use parchmint_editor_core::EditorCoreSession;
use parchmint_preferences::AppearanceMode;
use parchmint_ui_api::{
    ExportArtifact, ExportArtifactToken, HistoryMaintenanceStatus, ProjectSnapshot,
};
use parchmint_workspace_state::{
    ExplorerWorkspaceState, OpenTabState, PaneLayout, SavedViewState, WorkspaceMode,
    WorkspaceSnapshot,
};

use crate::{
    EditorFixture, EditorMessage, EditorPane, EditorWorkspace, InspectorContext, Point,
    RibbonDestination, TabSpec,
};

/// Project fixture families used by deterministic presentation tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectFixture {
    Explorer,
    Cards,
    GlobalSearch,
    History,
    RecentlyDeleted,
    SettingsAppearance,
    Export,
    ErrorRecovery,
}

/// The mutually exclusive left-sidebar surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarSurface {
    Explorer,
    GlobalSearch,
}

/// The interaction used to update the shared hierarchy selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionGesture {
    Replace,
    Additive,
    ContiguousRange,
}

/// User-creatable hierarchy node kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchyItemKind {
    Group,
    Document,
}

/// A hierarchy drop target expressed without GUI-framework values.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum DragDestination {
    BeforeSibling(String),
    AfterSibling(String),
    IntoGroup(String),
    EditorPane(EditorPane),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeClipboardKind {
    Copy,
    Cut,
}

#[derive(Debug, Clone)]
struct TreeClipboard {
    session: u64,
    kind: TreeClipboardKind,
    node_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchySurface {
    Explorer,
    Cards,
}

#[derive(Debug, Clone)]
struct HierarchyPointerDrag {
    source_id: String,
    destination: Option<DragDestination>,
    surface: Option<HierarchySurface>,
    preview: Option<ExplorerState>,
    selected_before: BTreeSet<String>,
    anchor_before: Option<String>,
    grab_offset: Point,
    card_width: f32,
    from_card: bool,
    /// A dragged group travels collapsed as one atomic card. These remember
    /// scopes the source group was expanded in so the drop (or cancel)
    /// restores exactly the pre-drag disclosure state.
    collapsed_cards_group: Option<String>,
    collapsed_explorer_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HierarchyRename {
    node_id: String,
    title: String,
}

#[derive(Debug, Clone)]
struct PendingHierarchyCreation {
    parent_id: String,
    kind: HierarchyItemKind,
    title: Option<String>,
    open_document: bool,
}
const CREATION_DRAFT_ID: &str = "pending-hierarchy-creation";

/// Deterministic validation for one drag operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragValidity {
    Allowed,
    RejectedCycle,
    RejectedDocumentParent,
    RejectedMissingNode,
    RejectedNoOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HierarchyNodeKind {
    Root,
    Group,
    Document,
}

/// Public, read-only hierarchy kind used by Explorer and Cards renderers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchyRowKind {
    Root,
    Group,
    Document,
}

/// Standard keyboard movement within the visible Explorer tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplorerNavigation {
    Previous,
    Next,
    ExpandOrFirstChild,
    CollapseOrParent,
}

pub(crate) const EXPLORER_ROW_EXTENT: f32 = 30.0;
const EXPLORER_WINDOW_OVERSCAN_ROWS: usize = 5;
const EXPLORER_WINDOW_SHIFT_ROWS: usize = 5;

#[derive(Debug, Clone)]
struct HierarchyNode {
    id: String,
    title: String,
    section_id: String,
    parent: Option<String>,
    children: Vec<String>,
    kind: HierarchyNodeKind,
    document_id: Option<String>,
    synopsis: String,
}

impl HierarchyNode {
    fn new(
        id: &str,
        title: &str,
        section_id: &str,
        parent: Option<&str>,
        kind: HierarchyNodeKind,
    ) -> Self {
        Self {
            id: id.to_owned(),
            title: title.to_owned(),
            section_id: section_id.to_owned(),
            parent: parent.map(str::to_owned),
            children: Vec::new(),
            kind,
            document_id: (kind == HierarchyNodeKind::Document).then(|| id.to_owned()),
            synopsis: String::new(),
        }
    }
}

/// One ordered Explorer row without exposing the mutable hierarchy internals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplorerRow<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub synopsis: &'a str,
    pub section_id: &'a str,
    pub parent_id: Option<&'a str>,
    pub child_ids: Vec<&'a str>,
    pub kind: HierarchyRowKind,
    pub document_id: Option<&'a str>,
    pub expanded: bool,
    pub selected: bool,
    pub cut_pending: bool,
}

/// Shared Explorer/Cards hierarchy and selection presentation.
#[derive(Debug, Clone)]
pub struct ExplorerState {
    nodes: BTreeMap<String, HierarchyNode>,
    roots: Vec<String>,
    expanded: BTreeSet<String>,
    selected: BTreeSet<String>,
    selection_anchor: Option<String>,
    cut_pending: BTreeSet<String>,
}

impl ExplorerState {
    pub(crate) fn fixture() -> Self {
        let mut nodes = BTreeMap::new();
        for node in [
            HierarchyNode::new(
                "manuscript",
                "Manuscript",
                "manuscript",
                None,
                HierarchyNodeKind::Root,
            ),
            HierarchyNode::new(
                "part-one",
                "Part One",
                "manuscript",
                Some("manuscript"),
                HierarchyNodeKind::Group,
            ),
            HierarchyNode::new(
                "chapter-one",
                "Chapter One",
                "manuscript",
                Some("part-one"),
                HierarchyNodeKind::Document,
            ),
            HierarchyNode::new(
                "chapter-two",
                "Chapter Two",
                "manuscript",
                Some("part-one"),
                HierarchyNodeKind::Document,
            ),
            HierarchyNode::new(
                "chapter-three",
                "Chapter Three",
                "manuscript",
                Some("manuscript"),
                HierarchyNodeKind::Document,
            ),
            HierarchyNode::new(
                "research",
                "Research",
                "research",
                None,
                HierarchyNodeKind::Root,
            ),
            HierarchyNode::new(
                "research-notes",
                "Research Notes",
                "research",
                Some("research"),
                HierarchyNodeKind::Document,
            ),
        ] {
            nodes.insert(node.id.clone(), node);
        }
        for (parent, children) in [
            (
                "manuscript",
                vec!["part-one".to_owned(), "chapter-three".to_owned()],
            ),
            (
                "part-one",
                vec!["chapter-one".to_owned(), "chapter-two".to_owned()],
            ),
            ("research", vec!["research-notes".to_owned()]),
        ] {
            nodes
                .get_mut(parent)
                .expect("fixture parent exists")
                .children = children;
        }
        nodes
            .get_mut("chapter-one")
            .expect("fixture document exists")
            .synopsis = "A first-person opening beside the river.".to_owned();
        Self {
            nodes,
            roots: vec!["manuscript".to_owned(), "research".to_owned()],
            expanded: BTreeSet::from([
                "manuscript".to_owned(),
                "part-one".to_owned(),
                "research".to_owned(),
            ]),
            selected: BTreeSet::new(),
            selection_anchor: None,
            cut_pending: BTreeSet::new(),
        }
    }

    pub(crate) fn from_project(project: &Project) -> Self {
        let mut nodes = BTreeMap::new();
        for (id, node) in project.nodes.iter() {
            let id = stable_id_string(id.as_bytes());
            let section = project
                .nodes
                .section(node.id)
                .expect("a validated project node belongs to a fixed section");
            let kind = match node.kind {
                NodeKind::Root(_) => HierarchyNodeKind::Root,
                NodeKind::Group => HierarchyNodeKind::Group,
                NodeKind::Document(_) => HierarchyNodeKind::Document,
            };
            let document_id = match node.kind {
                NodeKind::Document(document_id) => Some(stable_id_string(document_id.as_bytes())),
                NodeKind::Root(_) | NodeKind::Group => None,
            };
            nodes.insert(
                id.clone(),
                HierarchyNode {
                    id,
                    title: node.title.clone(),
                    section_id: stable_id_string(section.root_id().as_bytes()),
                    parent: project
                        .nodes
                        .parent(node.id)
                        .map(|parent| stable_id_string(parent.as_bytes())),
                    children: project
                        .nodes
                        .children(node.id)
                        .iter()
                        .map(|child| stable_id_string(child.as_bytes()))
                        .collect(),
                    kind,
                    document_id,
                    synopsis: node.synopsis.clone(),
                },
            );
        }
        let roots = ProjectSection::ALL
            .into_iter()
            .filter(|section| *section != ProjectSection::Unfiled)
            .map(|section| stable_id_string(section.root_id().as_bytes()))
            .collect::<Vec<_>>();
        Self {
            nodes,
            expanded: roots.iter().cloned().collect(),
            roots,
            selected: BTreeSet::new(),
            selection_anchor: None,
            cut_pending: BTreeSet::new(),
        }
    }

    pub(crate) fn reconcile_project(&mut self, project: &Project) {
        let mut authoritative = Self::from_project(project);
        authoritative.expanded = self
            .expanded
            .iter()
            .filter(|id| {
                authoritative.nodes.get(*id).is_some_and(|node| {
                    matches!(
                        node.kind,
                        HierarchyNodeKind::Root | HierarchyNodeKind::Group
                    )
                })
            })
            .cloned()
            .collect();
        authoritative.selected = self
            .selected
            .iter()
            .filter(|id| authoritative.nodes.contains_key(*id))
            .cloned()
            .collect();
        authoritative.selection_anchor = self
            .selection_anchor
            .as_ref()
            .filter(|id| authoritative.nodes.contains_key(*id))
            .cloned();
        authoritative.cut_pending = self
            .cut_pending
            .iter()
            .filter(|id| {
                authoritative
                    .nodes
                    .get(*id)
                    .is_some_and(|node| node.kind != HierarchyNodeKind::Root)
            })
            .cloned()
            .collect();
        authoritative.normalize_selection();
        *self = authoritative;
    }

    /// All hierarchy rows in canonical root and child order.
    pub fn rows(&self) -> Vec<ExplorerRow<'_>> {
        self.preorder_ids()
            .into_iter()
            .filter_map(|id| self.row(id))
            .collect()
    }

    /// Builds only the visible rows around the Explorer viewport. Traversal
    /// counts the complete expanded tree for spacer geometry, but allocates row
    /// projections only for mounted items.
    pub(crate) fn visible_row_window(
        &self,
        scroll_offset: f32,
        viewport_height: f32,
        force_full: bool,
    ) -> ExplorerRowWindow<'_> {
        let range = self.window_range(scroll_offset, viewport_height);
        let mut pending = self
            .roots
            .iter()
            .rev()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let mut visible_ids = Vec::new();
        while let Some(node_id) = pending.pop() {
            let Some(node) = self.nodes.get(node_id) else {
                continue;
            };
            visible_ids.push(node_id);
            if self.expanded.contains(node_id) {
                pending.extend(node.children.iter().rev().map(String::as_str));
            }
        }
        let start = if force_full {
            0
        } else {
            range
                .start
                .min(visible_ids.len().saturating_sub(range.end - range.start))
        };
        let end = if force_full {
            visible_ids.len()
        } else {
            range.end.min(visible_ids.len()).max(start)
        };
        let rows = visible_ids[start..end]
            .iter()
            .filter_map(|node_id| self.row(node_id))
            .collect();
        ExplorerRowWindow {
            top_padding: start as f32 * EXPLORER_ROW_EXTENT,
            bottom_padding: visible_ids.len().saturating_sub(end) as f32 * EXPLORER_ROW_EXTENT,
            rows,
        }
    }

    pub(crate) fn window_range(
        &self,
        scroll_offset: f32,
        viewport_height: f32,
    ) -> std::ops::Range<usize> {
        let first_visible = (scroll_offset.max(0.0) / EXPLORER_ROW_EXTENT) as usize;
        let start_before_quantization = first_visible.saturating_sub(EXPLORER_WINDOW_OVERSCAN_ROWS);
        let start =
            start_before_quantization / EXPLORER_WINDOW_SHIFT_ROWS * EXPLORER_WINDOW_SHIFT_ROWS;
        let viewport_rows = (viewport_height.max(0.0) / EXPLORER_ROW_EXTENT).ceil() as usize;
        let capacity = viewport_rows
            .saturating_add(EXPLORER_WINDOW_OVERSCAN_ROWS * 2)
            .saturating_add(EXPLORER_WINDOW_SHIFT_ROWS - 1);
        start..start.saturating_add(capacity)
    }

    pub(crate) fn root_rows(&self) -> impl Iterator<Item = ExplorerRow<'_>> {
        self.roots.iter().filter_map(|id| self.row(id))
    }

    fn visible_ids(&self) -> Vec<&str> {
        self.preorder_ids()
            .into_iter()
            .filter(|id| self.ancestors_are_expanded(id))
            .collect()
    }

    fn navigate_visible(&mut self, navigation: ExplorerNavigation) -> bool {
        let visible = self
            .visible_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let selected = self.selected_ids().into_iter().next().map(str::to_owned);
        let Some(current) = selected.or_else(|| visible.first().cloned()) else {
            return false;
        };
        let current_index = visible
            .iter()
            .position(|candidate| candidate == &current)
            .unwrap_or_default();
        let target = match navigation {
            ExplorerNavigation::Previous => current_index
                .checked_sub(1)
                .and_then(|index| visible.get(index).cloned()),
            ExplorerNavigation::Next => visible.get(current_index + 1).cloned(),
            ExplorerNavigation::ExpandOrFirstChild => {
                let Some((can_expand, first_child)) = self.nodes.get(&current).map(|node| {
                    (
                        matches!(
                            node.kind,
                            HierarchyNodeKind::Root | HierarchyNodeKind::Group
                        ),
                        node.children.first().cloned(),
                    )
                }) else {
                    return false;
                };
                if !can_expand {
                    return false;
                }
                if !self.expanded.contains(&current) {
                    self.expanded.insert(current);
                    return true;
                }
                first_child
            }
            ExplorerNavigation::CollapseOrParent => {
                let Some(node) = self.nodes.get(&current) else {
                    return false;
                };
                let parent = node.parent.clone();
                if self.expanded.remove(&current) {
                    return true;
                }
                parent
            }
        };
        let Some(target) = target else {
            return false;
        };
        self.select(&target, SelectionGesture::Replace);
        true
    }

    /// A single hierarchy row by its serialized typed node ID.
    pub fn row(&self, node_id: &str) -> Option<ExplorerRow<'_>> {
        let node = self.nodes.get(node_id)?;
        Some(ExplorerRow {
            id: &node.id,
            title: &node.title,
            synopsis: &node.synopsis,
            section_id: &node.section_id,
            parent_id: node.parent.as_deref(),
            child_ids: node.children.iter().map(String::as_str).collect(),
            kind: match node.kind {
                HierarchyNodeKind::Root => HierarchyRowKind::Root,
                HierarchyNodeKind::Group => HierarchyRowKind::Group,
                HierarchyNodeKind::Document => HierarchyRowKind::Document,
            },
            document_id: node.document_id.as_deref(),
            expanded: self.expanded.contains(node_id),
            selected: self.selected.contains(node_id),
            cut_pending: self.cut_pending.contains(node_id),
        })
    }

    fn contains_document(&self, document_id: &str) -> bool {
        self.nodes
            .values()
            .any(|node| node.document_id.as_deref() == Some(document_id))
    }

    pub fn title_for_document(&self, document_id: &str) -> Option<&str> {
        self.nodes
            .values()
            .find(|node| node.document_id.as_deref() == Some(document_id))
            .map(|node| node.title.as_str())
    }

    pub fn node_id_for_document(&self, document_id: &str) -> Option<&str> {
        self.nodes
            .values()
            .find(|node| node.document_id.as_deref() == Some(document_id))
            .map(|node| node.id.as_str())
    }

    /// Ordered hierarchy titles for a document, from its root section through
    /// the document itself. Editor panes use this to show their own compact
    /// context path without deriving presentation from Explorer selection.
    pub fn breadcrumb_for_document(&self, document_id: &str) -> Option<Vec<&str>> {
        let node_id = self.node_id_for_document(document_id)?;
        let mut node_ids = self.ancestors(node_id);
        node_ids.reverse();
        node_ids.push(node_id);
        Some(
            node_ids
                .into_iter()
                .filter_map(|id| self.nodes.get(id))
                .filter(|node| {
                    node.id != stable_id_string(ProjectSection::Unfiled.root_id().as_bytes())
                })
                .map(|node| node.title.as_str())
                .collect(),
        )
    }

    fn reveal_document(&mut self, document_id: &str) -> bool {
        let Some(node_id) = self.node_id_for_document(document_id).map(str::to_owned) else {
            return false;
        };
        let ancestors = self
            .ancestors(&node_id)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        self.expanded.extend(ancestors);
        self.select(&node_id, SelectionGesture::Replace);
        true
    }

    /// Selected nodes in deterministic visible hierarchy order.
    pub fn selected_ids(&self) -> Vec<&str> {
        self.preorder_ids()
            .into_iter()
            .filter(|id| self.selected.contains(*id))
            .collect()
    }

    /// Root section IDs in their explicit order.
    pub fn root_ids(&self) -> Vec<&str> {
        self.roots.iter().map(String::as_str).collect()
    }

    pub fn title(&self, node_id: &str) -> Option<&str> {
        self.nodes.get(node_id).map(|node| node.title.as_str())
    }

    pub fn synopsis(&self, node_id: &str) -> Option<&str> {
        self.nodes.get(node_id).map(|node| node.synopsis.as_str())
    }

    pub fn section_id(&self, node_id: &str) -> Option<&str> {
        self.nodes.get(node_id).map(|node| node.section_id.as_str())
    }

    pub fn is_expanded(&self, node_id: &str) -> bool {
        self.expanded.contains(node_id)
    }

    pub fn is_cut_pending(&self, node_id: &str) -> bool {
        self.cut_pending.contains(node_id)
    }

    pub fn drag_validity(&self, source_id: &str, destination: DragDestination) -> DragValidity {
        let Some(source) = self.nodes.get(source_id) else {
            return DragValidity::RejectedMissingNode;
        };
        match destination {
            DragDestination::EditorPane(_) => {
                if source.kind == HierarchyNodeKind::Document {
                    DragValidity::Allowed
                } else {
                    DragValidity::RejectedDocumentParent
                }
            }
            DragDestination::IntoGroup(target_id) => {
                let Some(target) = self.nodes.get(&target_id) else {
                    return DragValidity::RejectedMissingNode;
                };
                if source_id == target_id || self.is_ancestor(source_id, &target_id) {
                    return DragValidity::RejectedCycle;
                }
                if !matches!(
                    target.kind,
                    HierarchyNodeKind::Root | HierarchyNodeKind::Group
                ) {
                    return DragValidity::RejectedDocumentParent;
                }
                DragValidity::Allowed
            }
            DragDestination::BeforeSibling(target_id)
            | DragDestination::AfterSibling(target_id) => {
                let Some(target) = self.nodes.get(&target_id) else {
                    return DragValidity::RejectedMissingNode;
                };
                if source_id == target_id {
                    return DragValidity::RejectedNoOp;
                }
                if self.is_ancestor(source_id, &target_id) {
                    return DragValidity::RejectedCycle;
                }
                if target.parent.is_none() {
                    return DragValidity::RejectedDocumentParent;
                }
                DragValidity::Allowed
            }
        }
    }

    fn select(&mut self, node_id: &str, gesture: SelectionGesture) {
        if !self.nodes.contains_key(node_id) {
            return;
        }
        match gesture {
            SelectionGesture::Replace => {
                self.selected.clear();
                self.selected.insert(node_id.to_owned());
                self.selection_anchor = Some(node_id.to_owned());
            }
            SelectionGesture::Additive => {
                if !self.selected.remove(node_id) {
                    self.selected.insert(node_id.to_owned());
                }
                self.selection_anchor = Some(node_id.to_owned());
            }
            SelectionGesture::ContiguousRange => {
                let order = self.preorder_ids();
                let Some(target) = order.iter().position(|candidate| *candidate == node_id) else {
                    return;
                };
                let anchor = self
                    .selection_anchor
                    .as_deref()
                    .and_then(|anchor| order.iter().position(|candidate| *candidate == anchor))
                    .unwrap_or(target);
                let (start, end) = if anchor <= target {
                    (anchor, target)
                } else {
                    (target, anchor)
                };
                self.selected = order[start..=end]
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect();
            }
        }
        self.normalize_selection();
    }

    pub(crate) fn toggle_expanded(&mut self, node_id: &str) {
        let is_container = self.nodes.get(node_id).is_some_and(|node| {
            matches!(
                node.kind,
                HierarchyNodeKind::Root | HierarchyNodeKind::Group
            )
        });
        if !is_container {
            return;
        }
        if self.expanded.remove(node_id) {
            // A collapsed branch cannot leave keyboard focus on an invisible
            // descendant: F2 and Enter must always act on a rendered row.
            if self
                .selected
                .iter()
                .any(|selected| selected != node_id && self.is_ancestor(node_id, selected))
            {
                self.select(node_id, SelectionGesture::Replace);
            }
        } else {
            self.expanded.insert(node_id.to_owned());
        }
    }

    fn rename(&mut self, node_id: &str, title: String) {
        if let Some(node) = self.nodes.get_mut(node_id)
            && !title.trim().is_empty()
        {
            node.title = title;
        }
    }

    fn set_synopsis(&mut self, node_id: &str, synopsis: String) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.synopsis = synopsis;
        }
    }

    fn mark_cut(&mut self) -> bool {
        let selected = self.normalized_selected_ids();
        if selected.is_empty()
            || selected.iter().any(|id| {
                self.nodes
                    .get(*id)
                    .is_none_or(|node| node.kind == HierarchyNodeKind::Root)
            })
        {
            return false;
        }
        self.cut_pending = selected.into_iter().map(str::to_owned).collect();
        true
    }

    fn cancel_cut(&mut self) {
        self.cut_pending.clear();
    }

    fn complete_cut(&mut self) {
        self.cut_pending.clear();
    }

    fn normalized_selected_ids(&self) -> Vec<&str> {
        self.selected_ids()
    }

    fn normalize_selection(&mut self) {
        let selected = self.selected.clone();
        self.selected = selected
            .iter()
            .filter(|node_id| {
                !self
                    .ancestors(node_id)
                    .into_iter()
                    .any(|ancestor| selected.contains(ancestor))
            })
            .cloned()
            .collect();
    }

    fn ancestors(&self, node_id: &str) -> Vec<&str> {
        let mut ancestors = Vec::new();
        let mut parent = self
            .nodes
            .get(node_id)
            .and_then(|node| node.parent.as_deref());
        while let Some(parent_id) = parent {
            ancestors.push(parent_id);
            parent = self
                .nodes
                .get(parent_id)
                .and_then(|node| node.parent.as_deref());
        }
        ancestors
    }

    fn is_ancestor(&self, ancestor_id: &str, node_id: &str) -> bool {
        self.ancestors(node_id).contains(&ancestor_id)
    }

    fn ancestors_are_expanded(&self, node_id: &str) -> bool {
        self.ancestors(node_id)
            .into_iter()
            .all(|ancestor| self.expanded.contains(ancestor))
    }

    fn depth(&self, node_id: &str) -> usize {
        self.ancestors(node_id).len()
    }

    fn preorder_ids(&self) -> Vec<&str> {
        let mut order = Vec::new();
        for root in &self.roots {
            self.append_preorder(root, &mut order);
        }
        order
    }

    fn append_preorder<'a>(&'a self, node_id: &'a str, order: &mut Vec<&'a str>) {
        order.push(node_id);
        if let Some(node) = self.nodes.get(node_id) {
            for child in &node.children {
                self.append_preorder(child, order);
            }
        }
    }
}

pub(crate) struct ExplorerRowWindow<'a> {
    pub rows: Vec<ExplorerRow<'a>>,
    pub top_padding: f32,
    pub bottom_padding: f32,
}

/// Cards-specific projection over the shared hierarchy state.
#[derive(Clone)]
pub struct CardsState<'a> {
    explorer: &'a ExplorerState,
    expanded: &'a BTreeSet<String>,
    details_expanded: &'a BTreeSet<String>,
    disclosures: &'a BTreeMap<String, crate::motion::Disclosure>,
    section_id: &'a str,
    word_counts: Rc<BTreeMap<String, usize>>,
    scroll_offset: f32,
    measurements: &'a RefCell<BTreeMap<String, (u64, f32)>>,
    grid_cache: &'a RefCell<Option<(u64, Rc<CardsGridLayout>)>>,
    drag_destination: Option<&'a DragDestination>,
    last_activated_document: Option<&'a str>,
    visible_metadata_labels: Vec<&'a str>,
    definitions: &'a BTreeMap<String, MetadataDefinition>,
    field_order: &'a [String],
    values: &'a BTreeMap<(String, String), String>,
}

pub(crate) const CARDS_ROW_GAP: f32 = 9.0;
const CARDS_WINDOW_SIZE: usize = 48;

/// The mounted portion of a Cards outline and the space represented by rows
/// outside that portion.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CardsWindow {
    pub start: usize,
    pub end: usize,
    pub top_padding: f32,
    pub bottom_padding: f32,
    pub rows: Vec<CardsGridRow>,
    pub generation: u64,
    ids: Rc<Vec<String>>,
}

#[derive(Debug)]
struct CardsGridLayout {
    rows: Vec<CardsGridRow>,
    ids: Rc<Vec<String>>,
    offsets: Vec<f32>,
    generation: u64,
}

impl std::ops::Deref for CardsGridLayout {
    type Target = [CardsGridRow];

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CardsGridRow {
    pub add_to: Option<String>,
    pub depth: usize,
    pub start: usize,
    pub end: usize,
    pub height: f32,
    pub disclosures: Vec<String>,
    pub tail_reserve: f32,
}

/// One ordered Cards item with effective visible metadata values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardItem<'a> {
    pub(crate) editable_metadata: Vec<(&'a str, &'a str)>,
    pub(crate) has_hidden_metadata: bool,
    pub node_id: &'a str,
    pub document_id: Option<&'a str>,
    pub title: &'a str,
    pub synopsis: &'a str,
    pub words: usize,
    pub kind: HierarchyRowKind,
    pub depth: usize,
    pub expanded: bool,
    pub details_expanded: bool,
    pub visible: bool,
    pub selected: bool,
    pub metadata: Vec<(&'a str, &'a str, Option<&'a str>)>,
}

impl<'a> CardsState<'a> {
    fn group_mounted(&self, id: &str) -> bool {
        // The zero-height closing rows must remain mounted for one final
        // redraw so their completion message can clear the disclosure.
        self.expanded.contains(id) || self.disclosures.contains_key(id)
    }

    pub fn section_id(&self) -> &str {
        self.section_id
    }

    pub(crate) const fn scroll_offset(&self) -> f32 {
        self.scroll_offset
    }

    pub const fn shows_hierarchy(&self) -> bool {
        true
    }

    pub fn drag_destination(&self) -> Option<&DragDestination> {
        self.drag_destination
    }

    pub fn visible_metadata_labels(&self) -> Vec<&str> {
        self.visible_metadata_labels.clone()
    }

    pub fn selected_ids(&self) -> Vec<&str> {
        self.explorer.selected_ids()
    }

    pub fn last_activated_document(&self) -> Option<&str> {
        self.last_activated_document
    }

    /// Only a bounded window of grid rows is mounted.
    pub const fn is_virtualized(&self) -> bool {
        true
    }

    pub(crate) fn motion_generation(&self) -> u64 {
        let mut hash = DefaultHasher::new();
        self.section_id.hash(&mut hash);
        self.expanded.hash(&mut hash);
        // Detail expansion changes row height immediately. Reserve positional
        // reflow for hierarchy changes so later rows cannot cross enlarged cards.
        for id in self.explorer.preorder_ids() {
            id.hash(&mut hash);
            self.explorer.nodes[id].parent.hash(&mut hash);
        }
        hash.finish()
    }

    /// Complete projection for contracts and diagnostics; rendering uses a window.
    pub fn items(&self) -> Vec<CardItem<'a>> {
        self.explorer
            .preorder_ids()
            .into_iter()
            .filter(|&node_id| {
                node_id != self.section_id
                    && self
                        .explorer
                        .nodes
                        .get(node_id)
                        .is_some_and(|node| node.section_id == self.section_id)
            })
            .filter_map(|node_id| {
                let mut item = self.item(node_id)?;
                item.visible = self.is_visible_item(node_id);
                Some(item)
            })
            .collect()
    }

    pub fn visible_item_count(&self) -> usize {
        self.explorer
            .preorder_ids()
            .into_iter()
            .filter(|node_id| self.is_visible_item(node_id))
            .count()
    }

    fn grid_rows(&self, columns: usize, width: f32) -> Rc<CardsGridLayout> {
        let mut hash = DefaultHasher::new();
        (
            columns,
            width.to_bits(),
            self.section_id,
            self.expanded,
            self.details_expanded,
        )
            .hash(&mut hash);
        for (id, disclosure) in self.disclosures {
            (id, disclosure.visible_fraction().to_bits()).hash(&mut hash);
        }
        let signature = hash.finish();
        if let Some((previous, rows)) = self.grid_cache.borrow().as_ref()
            && *previous == signature
        {
            return Rc::clone(rows);
        }
        let ids = self
            .explorer
            .preorder_ids()
            .into_iter()
            .filter(|node_id| self.is_visible_item(node_id))
            .collect::<Vec<_>>();
        let mut rows: Vec<CardsGridRow> = Vec::new();
        let mut measurements = self.measurements.borrow_mut();
        measurements.retain(|id, _| self.explorer.nodes.contains_key(id));
        let mut groups: Vec<(String, usize)> = Vec::new();
        for (index, &node_id) in ids.iter().enumerate() {
            let node = &self.explorer.nodes[node_id];
            let item = self.item(node_id).expect("visible card");
            while groups.last().is_some_and(|(_, depth)| *depth >= item.depth) {
                let (parent, depth) = groups.pop().expect("expanded parent");
                rows.push(CardsGridRow {
                    disclosures: Vec::new(),
                    tail_reserve: 0.0,
                    start: index,
                    end: index,
                    height: crate::cards_layout::ADD_HEIGHT + CARDS_ROW_GAP,
                    add_to: Some(parent),
                    depth: depth + 1,
                });
            }
            if item.kind == HierarchyRowKind::Group && self.group_mounted(node_id) {
                groups.push((node_id.to_owned(), item.depth));
            }

            let card_width = item.grid_width(width, columns.max(1));
            let mut hasher = DefaultHasher::new();
            (
                card_width.to_bits(),
                item.title,
                item.synopsis,
                item.kind == HierarchyRowKind::Group,
                item.words,
                item.expanded,
                item.details_expanded,
                item.has_hidden_metadata,
                &item.editable_metadata,
            )
                .hash(&mut hasher);
            let signature = hasher.finish();
            // Scrolling and hover must not reshape unchanged text.
            let height = match measurements.get(node_id) {
                Some(&(previous, height)) if previous == signature => height,
                _ => {
                    let height = item.row_height(card_width);
                    measurements.insert(node_id.to_owned(), (signature, height));
                    height
                }
            };
            let shares_row = rows.last().is_some_and(|row| {
                if row.add_to.is_some() {
                    return false;
                }
                let first = &self.explorer.nodes[ids[row.start]];
                !(node.kind == HierarchyNodeKind::Group && item.expanded)
                    && !(first.kind == HierarchyNodeKind::Group
                        && self.expanded.contains(ids[row.start]))
                    && node.parent == first.parent
                    && row.end - row.start < columns.max(1)
            });
            if shares_row {
                let row = rows.last_mut().expect("existing grid row");
                row.end = index + 1;
                row.height = row.height.max(height);
            } else {
                rows.push(CardsGridRow {
                    disclosures: Vec::new(),
                    tail_reserve: 0.0,
                    add_to: None,
                    depth: item.depth,
                    start: index,
                    end: index + 1,
                    height,
                });
            }
        }
        drop(measurements);
        while let Some((parent, depth)) = groups.pop() {
            rows.push(CardsGridRow {
                disclosures: Vec::new(),
                tail_reserve: 0.0,
                start: ids.len(),
                end: ids.len(),
                height: crate::cards_layout::ADD_HEIGHT + CARDS_ROW_GAP,
                add_to: Some(parent),
                depth: depth + 1,
            });
        }
        rows.push(CardsGridRow {
            disclosures: Vec::new(),
            tail_reserve: 0.0,
            start: ids.len(),
            end: ids.len(),
            height: crate::cards_layout::ADD_HEIGHT + CARDS_ROW_GAP,
            add_to: Some(self.section_id.to_owned()),
            depth: 0,
        });
        let mut compact: Vec<CardsGridRow> = Vec::new();
        for row in rows {
            if let Some(parent) = &row.add_to
                && let Some(previous) = compact.last_mut()
                && previous.add_to.is_none()
                && previous.end > previous.start
                && previous.end - previous.start < columns.max(1)
                && let Some(first) = self.explorer.nodes.get(ids[previous.start])
                && !(first.kind == HierarchyNodeKind::Group
                    && self.expanded.contains(ids[previous.start]))
                && first.parent.as_ref() == Some(parent)
            {
                previous.add_to = row.add_to;
                previous.height = previous.height.max(row.height);
            } else {
                compact.push(row);
            }
        }
        let mut natural_heights = Vec::with_capacity(compact.len());
        for row in &mut compact {
            if row
                .add_to
                .as_deref()
                .is_some_and(|id| id != self.section_id)
            {
                row.height += crate::cards_layout::GROUP_GAP + 8.0;
            }
            natural_heights.push(row.height);
            let mut ancestor = if row.start < row.end {
                self.explorer.nodes[ids[row.start]].parent.as_deref()
            } else {
                row.add_to.as_deref()
            };
            while let Some(id) = ancestor {
                if let Some(disclosure) = self.disclosures.get(id) {
                    row.disclosures.push(id.to_owned());
                    row.height *= disclosure.visible_fraction();
                }
                ancestor = self
                    .explorer
                    .nodes
                    .get(id)
                    .and_then(|node| node.parent.as_deref());
            }
        }
        // A compact group can be taller than its full-width heading. Keep
        // that released space at the END of the group while its hidden header
        // morphs, so following groups never get pulled up before moving down.
        let mut openings = self
            .disclosures
            .keys()
            .filter_map(|id| self.item(id).map(|item| (id, item)))
            .collect::<Vec<_>>();
        openings.sort_by_key(|(_, item)| std::cmp::Reverse(item.depth));
        for (id, mut item) in openings {
            let Some(first) = compact
                .iter()
                .position(|row| row.start < row.end && ids[row.start] == id)
            else {
                continue;
            };
            let Some(last) = compact
                .iter()
                .position(|row| row.add_to.as_ref() == Some(id))
            else {
                continue;
            };
            item.expanded = false;
            item.details_expanded = false;
            let mut minimum = item.row_height(item.grid_width(width, columns.max(1)));
            let final_height: f32 = natural_heights[first..=last].iter().sum();
            // An empty group may finish shorter than its compact card. In
            // that case release the surplus continuously, never at completion.
            minimum += (final_height - minimum).min(0.0) * self.disclosures[id].visible_fraction();
            for ancestor in &compact[first].disclosures {
                minimum *= self.disclosures[ancestor].visible_fraction();
            }
            let current: f32 = compact[first..=last].iter().map(|row| row.height).sum();
            let reserve = (minimum - current).max(0.0);
            compact[last].tail_reserve += reserve;
            compact[last].height += reserve;
        }
        // Retained descendants separate rows that will share one compact row
        // after collapse. Release the joining row's allocation on the same
        // disclosure timeline, including its closing group gap. Otherwise a
        // last subgroup leaves an entire creation row until unmounting.
        if !self.disclosures.is_empty() {
            let mut collapsed = (*self.expanded).clone();
            for id in self.disclosures.keys() {
                collapsed.remove(id);
            }
            let no_disclosures = BTreeMap::new();
            let settled_cache = RefCell::new(None);
            let settled = CardsState {
                expanded: &collapsed,
                disclosures: &no_disclosures,
                grid_cache: &settled_cache,
                ..self.clone()
            }
            .grid_rows(columns, width);
            let mut current_rows = BTreeMap::new();
            for (index, row) in compact.iter().enumerate() {
                for &id in &ids[row.start..row.end] {
                    current_rows.insert(id.to_owned(), index);
                }
                if let Some(parent) = &row.add_to {
                    current_rows.insert(format!("add:{parent}"), index);
                }
            }
            for final_row in &settled.rows {
                let mut joining = settled.ids[final_row.start..final_row.end]
                    .iter()
                    .filter_map(|id| current_rows.get(id).copied())
                    .collect::<BTreeSet<_>>();
                if let Some(parent) = &final_row.add_to
                    && let Some(&index) = current_rows.get(&format!("add:{parent}"))
                {
                    joining.insert(index);
                }
                let joining = joining.into_iter().collect::<Vec<_>>();
                let Some((&first, rest)) =
                    joining.split_first().filter(|(_, rest)| !rest.is_empty())
                else {
                    continue;
                };
                let last = *rest.last().expect("joining row");
                let fraction = compact[first + 1..=last]
                    .iter()
                    .flat_map(|row| &row.disclosures)
                    .chain(&settled.ids[final_row.start..final_row.end])
                    .filter_map(|id| self.disclosures.get(id))
                    .map(crate::motion::Disclosure::visible_fraction)
                    .reduce(f32::min);
                if let Some(fraction) = fraction {
                    // The compact row now reserves the complete card extent.
                    // An opening heading's old tail reserve would count that
                    // space a second time before its children fill the group.
                    for id in settled.ids[final_row.start..final_row.end]
                        .iter()
                        .filter(|id| self.disclosures.contains_key(*id))
                    {
                        if let Some(row) = compact
                            .iter_mut()
                            .find(|row| row.add_to.as_ref() == Some(id))
                        {
                            row.height -= row.tail_reserve;
                            row.tail_reserve = 0.0;
                        }
                    }
                    compact[first].height +=
                        (final_row.height - natural_heights[first]) * (1.0 - fraction);
                    for &index in rest {
                        compact[index].height *= fraction;
                    }
                }
            }
        }
        let mut offsets = Vec::with_capacity(compact.len() + 1);
        offsets.push(0.0);
        for row in &compact {
            offsets.push(offsets.last().copied().unwrap_or_default() + row.height);
        }
        let layout = Rc::new(CardsGridLayout {
            rows: compact,
            ids: Rc::new(ids.into_iter().map(str::to_owned).collect()),
            offsets,
            generation: self.motion_generation(),
        });
        *self.grid_cache.borrow_mut() = Some((signature, Rc::clone(&layout)));
        layout
    }

    /// The mounted window starts at an arbitrary grid row, so resolve a live
    /// disclosure reserve by group identity rather than the window row index.
    pub(crate) fn group_tail_reserve(&self, columns: usize, width: f32, group_id: &str) -> f32 {
        self.grid_rows(columns, width)
            .rows
            .iter()
            .find(|row| row.add_to.as_deref() == Some(group_id))
            .map_or(0.0, |row| row.tail_reserve)
    }

    pub(crate) fn live_row_height(&self, columns: usize, width: f32, key: &str) -> f32 {
        let rows = self.grid_rows(columns, width);
        rows.iter()
            .find(|row| {
                (row.start < row.end && rows.ids[row.start] == key)
                    || (row.start == row.end && row.add_to.as_deref() == key.strip_prefix("add:"))
            })
            .map_or(0.0, |row| row.height)
    }

    fn settled_grid_rows(&self, columns: usize, width: f32) -> Rc<CardsGridLayout> {
        let no_disclosures = BTreeMap::new();
        let settled_cache = RefCell::new(None);
        let settled = CardsState {
            disclosures: &no_disclosures,
            grid_cache: &settled_cache,
            ..self.clone()
        };
        settled.grid_rows(columns, width)
    }

    /// Cards joining the compact group's row travel diagonally into their
    /// final cell. Rows that stay below the group follow the shrinking row
    /// allocation alone; shifting those rows vertically makes them overshoot.
    pub(crate) fn closing_packing_anchor(
        &self,
        columns: usize,
        width: f32,
        id: &str,
    ) -> Option<(String, iced::Vector)> {
        let rows = self.settled_grid_rows(columns, width);
        for row in rows.iter().filter(|row| row.start < row.end) {
            let ids = &rows.ids[row.start..row.end];
            let column = ids.iter().position(|item| item == id).or_else(|| {
                row.add_to
                    .as_ref()
                    .filter(|parent| format!("add:{parent}") == id)
                    .map(|_| ids.len())
            });
            if let Some(column) = column {
                let first = self.item(&ids[0])?;
                return Some((
                    ids[0].clone(),
                    iced::Vector::new(
                        column as f32 * (first.grid_width(width, columns) + 12.0),
                        0.0,
                    ),
                ));
            }
        }
        None
    }

    pub(crate) fn closing_packing_offsets(
        &self,
        columns: usize,
        width: f32,
    ) -> BTreeMap<String, iced::Vector> {
        if !self.disclosures.values().any(|motion| !motion.visible()) {
            return BTreeMap::new();
        }
        let current = self.grid_rows(columns, width);
        let final_rows = self.settled_grid_rows(columns, width);
        let placements = |cards: &CardsState<'_>, layout: &CardsGridLayout| {
            let mut result = BTreeMap::new();
            for (row_index, row) in layout.rows.iter().enumerate() {
                let y = layout.offsets[row_index];
                if row.start < row.end {
                    let first = cards.item(&layout.ids[row.start]).expect("grid card");
                    let indent = first.grid_indent(width);
                    let cell_width = first.grid_width(width, columns);
                    for (column, id) in layout.ids[row.start..row.end].iter().enumerate() {
                        result.insert(
                            id.clone(),
                            Point::new(indent + column as f32 * (cell_width + 12.0), y),
                        );
                    }
                    if let Some(parent) = &row.add_to {
                        result.insert(
                            format!("add:{parent}"),
                            Point::new(
                                indent + (row.end - row.start) as f32 * (cell_width + 12.0),
                                y,
                            ),
                        );
                    }
                } else if let Some(parent) = &row.add_to {
                    result.insert(
                        format!("add:{parent}"),
                        Point::new(crate::cards_layout::grid_indent(row.depth, width), y),
                    );
                }
            }
            result
        };
        let from = placements(self, &current);
        let to = placements(self, &final_rows);
        from.into_iter()
            .filter_map(|(id, start)| {
                let end = to.get(&id)?;
                let delta = iced::Vector::new(end.x() - start.x(), end.y() - start.y());
                (delta.x.abs() > 0.5).then_some((id, delta))
            })
            .collect()
    }

    pub(crate) fn item_window(&self, columns: usize, width: f32) -> CardsWindow {
        let rows = self.grid_rows(columns, width);
        let maximum_start = rows.len().saturating_sub(CARDS_WINDOW_SIZE);
        let start = rows
            .offsets
            .partition_point(|offset| *offset <= self.scroll_offset)
            .saturating_sub(1)
            .min(maximum_start);
        let end = (start + CARDS_WINDOW_SIZE).min(rows.len());
        CardsWindow {
            start: rows.get(start).map_or(0, |row| row.start),
            end: rows.get(end.saturating_sub(1)).map_or(0, |row| row.end),
            top_padding: rows.offsets[start],
            bottom_padding: (rows.offsets[rows.len()] - rows.offsets[end]).max(0.0),
            rows: rows[start..end].to_vec(),
            generation: rows.generation,
            ids: Rc::clone(&rows.ids),
        }
    }

    /// Mount the viewport plus overscan. A fixed 48-row window can otherwise
    /// mount hundreds of offscreen cards on wide displays.
    pub(crate) fn viewport_window(&self, columns: usize, width: f32, height: f32) -> CardsWindow {
        let rows = self.grid_rows(columns, width);
        let total = rows.offsets[rows.len()];
        let scroll_offset = self.scroll_offset.min((total - height).max(0.0));
        let overscan = (height * 1.5).max(240.0);
        let start = rows
            .offsets
            .partition_point(|offset| *offset < (scroll_offset - overscan * 0.5).max(0.0))
            .saturating_sub(1)
            .min(rows.len().saturating_sub(1));
        let end = rows
            .offsets
            .partition_point(|offset| *offset < scroll_offset + height + overscan)
            .max(start)
            .min(rows.len());
        CardsWindow {
            start: rows.get(start).map_or(0, |row| row.start),
            end: rows.get(end.saturating_sub(1)).map_or(0, |row| row.end),
            top_padding: rows.offsets[start],
            bottom_padding: (total - rows.offsets[end]).max(0.0),
            rows: rows[start..end].to_vec(),
            generation: rows.generation,
            ids: Rc::clone(&rows.ids),
        }
    }

    /// Single-column window for semantic diagnostics.
    pub fn windowed_items(&self) -> Vec<CardItem<'a>> {
        self.items_in_window(&self.item_window(1, 840.0))
    }

    pub(crate) fn items_in_window(&self, window: &CardsWindow) -> Vec<CardItem<'a>> {
        window.ids[window.start..window.end]
            .iter()
            .filter_map(|node_id| self.item(node_id))
            .collect()
    }

    pub(crate) fn item_by_id(&self, node_id: &str) -> Option<CardItem<'a>> {
        if node_id == self.section_id
            || self.explorer.nodes.get(node_id)?.section_id != self.section_id
        {
            return None;
        }
        let mut item = self.item(node_id)?;
        item.visible = self.is_visible_item(node_id);
        Some(item)
    }

    fn is_visible_item(&self, node_id: &str) -> bool {
        node_id != self.section_id
            && self
                .explorer
                .nodes
                .get(node_id)
                .is_some_and(|node| node.section_id == self.section_id)
            && self
                .explorer
                .ancestors(node_id)
                .iter()
                .all(|id| self.group_mounted(id))
    }

    fn item(&self, node_id: &str) -> Option<CardItem<'a>> {
        let (node_id, node) = self.explorer.nodes.get_key_value(node_id)?;
        let node_id = node_id.as_str();
        let node_key = node_id.to_owned();
        let metadata_with_visibility: Vec<_> = self
            .field_order
            .iter()
            .filter_map(|field_id| {
                let definition = self.definitions.get(field_id)?;
                (definition.applicability.applies_to_outline(node.kind)).then(|| {
                    // Defaults are copied when a node is created. Existing
                    // nodes without a stored value stay empty; a later
                    // definition edit must never rewrite their cards.
                    let value = self
                        .values
                        .get(&(node_key.clone(), field_id.clone()))
                        .map(String::as_str);
                    (
                        field_id.as_str(),
                        definition.label.as_str(),
                        value,
                        definition.visible_on_cards,
                    )
                })
            })
            .collect();
        let details_expanded = if node.kind == HierarchyNodeKind::Group {
            self.expanded.contains(node_id)
        } else {
            self.details_expanded.contains(node_id)
        };
        let has_hidden_metadata = !details_expanded
            && metadata_with_visibility
                .iter()
                .any(|(_, _, value, visible)| {
                    !visible && value.is_some_and(|value| !value.trim().is_empty())
                });
        let editable_metadata = metadata_with_visibility
            .iter()
            .filter(|(_, _, _, visible)| details_expanded || *visible)
            .map(|(_, label, value, _)| (*label, value.unwrap_or_default()))
            .collect();
        let metadata = metadata_with_visibility
            .into_iter()
            .map(|(id, label, value, _)| (id, label, value))
            .collect();
        Some(CardItem {
            details_expanded,
            has_hidden_metadata,
            editable_metadata,
            node_id,
            document_id: node.document_id.as_deref(),
            title: &node.title,
            synopsis: &node.synopsis,
            words: self.word_counts.get(node_id).copied().unwrap_or_default(),
            kind: match node.kind {
                HierarchyNodeKind::Root => HierarchyRowKind::Root,
                HierarchyNodeKind::Group => HierarchyRowKind::Group,
                HierarchyNodeKind::Document => HierarchyRowKind::Document,
            },
            depth: self.explorer.depth(node_id).saturating_sub(1),
            expanded: self.expanded.contains(node_id),
            visible: true,
            selected: self.explorer.selected.contains(node_id),
            metadata,
        })
    }
}

pub use parchmint_domain::{
    MetadataApplicability as MetadataFieldApplicability, MetadataTextKind as MetadataFieldTextKind,
    StyleProperty,
};
trait OutlineApplicability {
    fn applies_to_outline(self, kind: HierarchyNodeKind) -> bool;
}
impl OutlineApplicability for MetadataFieldApplicability {
    fn applies_to_outline(self, kind: HierarchyNodeKind) -> bool {
        matches!(
            (self, kind),
            (Self::Groups, HierarchyNodeKind::Group)
                | (Self::Documents, HierarchyNodeKind::Document)
                | (
                    Self::GroupsAndDocuments,
                    HierarchyNodeKind::Group | HierarchyNodeKind::Document
                )
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MetadataDefinition {
    label: String,
    description: Option<String>,
    applicability: MetadataFieldApplicability,
    text_kind: MetadataFieldTextKind,
    default_value: Option<String>,
    visible_on_cards: bool,
}

/// Inspector-facing Synopsis and metadata projection.
pub struct InspectorState<'a> {
    explorer: &'a ExplorerState,
    definitions: &'a BTreeMap<String, MetadataDefinition>,
    field_order: &'a [String],
    values: &'a BTreeMap<(String, String), String>,
}

/// One Inspector metadata row with both stored and effective values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorMetadataItem<'a> {
    pub field_id: &'a str,
    pub label: &'a str,
    pub description: Option<&'a str>,
    pub stored_value: Option<&'a str>,
    pub effective_value: Option<&'a str>,
    pub applicability: MetadataFieldApplicability,
    pub text_kind: MetadataFieldTextKind,
    pub visible_on_cards: bool,
}

impl<'a> InspectorState<'a> {
    pub const fn synopsis_is_multiline_plain_text(&self) -> bool {
        true
    }

    pub const fn metadata_is_ordered_by_settings(&self) -> bool {
        true
    }

    pub fn metadata_value(&self, node_id: &str, field_id: &str) -> Option<&str> {
        self.metadata_field_is_visible(node_id, field_id)
            .then(|| self.stored_metadata_value(node_id, field_id))
            .flatten()
    }

    pub fn stored_metadata_value(&self, node_id: &str, field_id: &str) -> Option<&str> {
        self.values
            .get(&(node_id.to_owned(), field_id.to_owned()))
            .map(String::as_str)
    }

    pub fn metadata_field_is_visible(&self, node_id: &str, field_id: &str) -> bool {
        let Some(node) = self.explorer.nodes.get(node_id) else {
            return false;
        };
        self.definitions
            .get(field_id)
            .is_some_and(|definition| definition.applicability.applies_to_outline(node.kind))
    }

    pub fn visible_field_ids(&self, node_id: &str) -> Vec<&str> {
        self.field_order
            .iter()
            .filter(|field| self.metadata_field_is_visible(node_id, field))
            .map(String::as_str)
            .collect()
    }

    /// Ordered metadata rows applicable to one selected hierarchy node.
    pub fn metadata_items(&self, node_id: &str) -> Vec<InspectorMetadataItem<'a>> {
        let Some(kind) = self.explorer.nodes.get(node_id).map(|node| node.kind) else {
            return Vec::new();
        };
        let definitions = self.definitions;
        let field_order = self.field_order;
        let values = self.values;
        field_order
            .iter()
            .filter_map(|field_id| {
                let definition = definitions.get(field_id)?;
                if !definition.applicability.applies_to_outline(kind) {
                    return None;
                }
                let stored_value = values
                    .get(&(node_id.to_owned(), field_id.clone()))
                    .map(String::as_str);
                Some(InspectorMetadataItem {
                    field_id,
                    label: &definition.label,
                    description: definition.description.as_deref(),
                    stored_value,
                    // Defaults copy on node creation. They are not a live fallback
                    // for an existing inspector value.
                    effective_value: stored_value,
                    applicability: definition.applicability,
                    text_kind: definition.text_kind,
                    visible_on_cards: definition.visible_on_cards,
                })
            })
            .collect()
    }
}

/// Stable settings definition exposed for headless verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataFieldSummary<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub description: Option<&'a str>,
    pub default_value: Option<&'a str>,
    pub visible_on_cards: bool,
    pub applicability: MetadataFieldApplicability,
    pub text_kind: MetadataFieldTextKind,
}

/// A Settings list/detail selection. IDs remain stable while labels change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsDetail {
    MetadataField(String),
    /// A local, not-yet-persisted metadata field. A name is required before it
    /// becomes part of the project, so opening the creation surface never
    /// leaves an abandoned "New field" in Settings or History.
    NewMetadataField,
    Style(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCategory {
    Shortcuts,
    Appearance,
    AiAssistant,
    Styles,
    Metadata,
    Dictionaries,
}

impl SettingsCategory {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Shortcuts => "Keyboard shortcuts",
            Self::Appearance => "Appearance",
            Self::AiAssistant => "AI assistant",
            Self::Styles => "Styles",
            Self::Metadata => "Metadata fields",
            Self::Dictionaries => "Dictionaries",
        }
    }
}

/// One stable Settings navigation item. The selection is always one of these
/// categories, even when its detail surface has no project-backed controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsCategoryItem {
    pub category: SettingsCategory,
    pub label: &'static str,
    pub selected: bool,
}

/// Dictionary storage scopes. Project words are authored project data; global
/// words are loaded separately from application preferences and never stored in
/// a project snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictionaryScope {
    Project,
    Global,
}

impl DictionaryScope {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Project => "Project dictionary",
            Self::Global => "Global dictionary",
        }
    }
}

/// One selectable dictionary scope. An unavailable scope has no editable
/// words in this presentation state, rather than a stale copied value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictionaryScopeItem {
    pub scope: DictionaryScope,
    pub label: &'static str,
    pub available: bool,
    pub selected: bool,
}

/// Settings projection for the fixed v1 spelling language and dictionary data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictionarySettingsState {
    project_words: Vec<String>,
    global_words: Option<Vec<String>>,
    word_draft: String,
    query: String,
    selected_scope: DictionaryScope,
    submitted_word: Option<(DictionaryScope, String)>,
}

impl DictionarySettingsState {
    fn fixture() -> Self {
        Self {
            project_words: Vec::new(),
            global_words: Some(Vec::new()),
            word_draft: String::new(),
            query: String::new(),
            selected_scope: DictionaryScope::Project,
            submitted_word: None,
        }
    }

    fn from_project(project: &Project) -> Self {
        Self {
            project_words: project.dictionary.iter().map(str::to_owned).collect(),
            global_words: None,
            word_draft: String::new(),
            query: String::new(),
            selected_scope: DictionaryScope::Project,
            submitted_word: None,
        }
    }

    pub fn word_draft(&self) -> &str {
        &self.word_draft
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub const fn language(&self) -> &'static str {
        "en-US"
    }

    pub const fn selected_scope(&self) -> DictionaryScope {
        self.selected_scope
    }

    pub const fn scope_available(&self, _scope: DictionaryScope) -> bool {
        true
    }

    pub fn scopes(&self) -> [DictionaryScopeItem; 2] {
        [DictionaryScope::Project, DictionaryScope::Global].map(|scope| DictionaryScopeItem {
            scope,
            label: scope.label(),
            available: self.scope_available(scope),
            selected: self.selected_scope == scope,
        })
    }

    pub fn words(&self) -> Option<&[String]> {
        match self.selected_scope {
            DictionaryScope::Project => Some(&self.project_words),
            DictionaryScope::Global => self.global_words.as_deref(),
        }
    }

    fn confirm_saved_word(&mut self, scope: DictionaryScope) {
        let Some((submitted_scope, word)) = &self.submitted_word else {
            return;
        };
        let words = match scope {
            DictionaryScope::Project => Some(self.project_words.as_slice()),
            DictionaryScope::Global => self.global_words.as_deref(),
        };
        if *submitted_scope != scope || !words.is_some_and(|words| words.contains(word)) {
            return;
        }
        if self.selected_scope == scope && self.word_draft.trim() == word {
            self.word_draft.clear();
        }
        self.submitted_word = None;
    }

    fn select_scope(&mut self, scope: DictionaryScope) {
        if self.scope_available(scope) {
            self.selected_scope = scope;
        }
    }
}

/// One style definition projected for Settings list/detail presentation.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleSummary<'a> {
    pub id: &'a str,
    pub display_name: &'a str,
    pub role: StyleRole,
    pub inherits: Option<&'a str>,
    pub properties: &'a StyleProperties,
}

/// Presentation state for project Settings.
#[derive(Debug, Clone)]
pub struct SettingsState {
    pub(crate) keybindings: parchmint_preferences::Keybindings,
    pub(crate) shortcut_recording: Option<String>,
    pub(crate) shortcut_error: Option<String>,
    pub(crate) shortcut_query: String,
    pub(crate) shortcuts_busy: bool,
    ui_zoom_percent: u16,
    appearance: AppearanceMode,
    dictionaries: DictionarySettingsState,
    metadata_definitions: BTreeMap<String, MetadataDefinition>,
    metadata_order: Vec<String>,
    new_metadata_field: Option<MetadataDefinition>,
    style_definitions: BTreeMap<String, StyleDefinition>,
    style_order: Vec<String>,
    style_property_drafts: BTreeMap<(String, StyleProperty), String>,
    selected_detail: Option<SettingsDetail>,
    selected_category: SettingsCategory,
    metadata_drag_source: Option<String>,
    metadata_drag_target: Option<(usize, bool)>,
}

impl SettingsState {
    pub const fn ui_zoom_percent(&self) -> u16 {
        self.ui_zoom_percent
    }
    fn fixture() -> Self {
        Self {
            keybindings: Default::default(),
            shortcut_recording: None,
            shortcut_error: None,
            shortcut_query: String::new(),
            shortcuts_busy: false,
            ui_zoom_percent: 100,
            appearance: AppearanceMode::System,
            dictionaries: DictionarySettingsState::fixture(),
            metadata_definitions: BTreeMap::from([
                (
                    "field-17".to_owned(),
                    MetadataDefinition {
                        label: "Point of view".to_owned(),
                        description: Some("Narrative perspective".to_owned()),
                        applicability: MetadataFieldApplicability::GroupsAndDocuments,
                        text_kind: MetadataFieldTextKind::SingleLine,
                        default_value: None,
                        visible_on_cards: true,
                    },
                ),
                (
                    "field-18".to_owned(),
                    MetadataDefinition {
                        label: "Location".to_owned(),
                        description: None,
                        applicability: MetadataFieldApplicability::Documents,
                        text_kind: MetadataFieldTextKind::SingleLine,
                        default_value: Some("Unknown".to_owned()),
                        visible_on_cards: true,
                    },
                ),
            ]),
            metadata_order: vec!["field-17".to_owned(), "field-18".to_owned()],
            new_metadata_field: None,
            style_definitions: StyleCatalog::default()
                .iter()
                .map(|definition| {
                    (
                        stable_id_string(definition.id.as_bytes()),
                        definition.clone(),
                    )
                })
                .collect(),
            style_order: StyleCatalog::default()
                .iter()
                .map(|definition| stable_id_string(definition.id.as_bytes()))
                .collect(),
            style_property_drafts: BTreeMap::new(),
            selected_detail: None,
            selected_category: SettingsCategory::Appearance,
            metadata_drag_source: None,
            metadata_drag_target: None,
        }
    }

    fn from_project(project: &Project, appearance: AppearanceMode) -> Self {
        let mut metadata_definitions = BTreeMap::new();
        let mut metadata_order = Vec::new();
        for definition in project.metadata.iter() {
            let id = stable_id_string(definition.id.as_bytes());
            metadata_order.push(id.clone());
            metadata_definitions.insert(
                id,
                MetadataDefinition {
                    label: definition.label.clone(),
                    description: definition.description.clone(),
                    applicability: match definition.applicability {
                        DomainMetadataApplicability::Groups => MetadataFieldApplicability::Groups,
                        DomainMetadataApplicability::Documents => {
                            MetadataFieldApplicability::Documents
                        }
                        DomainMetadataApplicability::GroupsAndDocuments => {
                            MetadataFieldApplicability::GroupsAndDocuments
                        }
                    },
                    text_kind: match definition.text_kind {
                        DomainMetadataTextKind::SingleLine => MetadataFieldTextKind::SingleLine,
                        DomainMetadataTextKind::Multiline => MetadataFieldTextKind::Multiline,
                    },
                    default_value: definition.default_value.clone(),
                    visible_on_cards: definition.visible_on_cards,
                },
            );
        }
        let style_order = project
            .styles
            .iter()
            .map(|definition| stable_id_string(definition.id.as_bytes()))
            .collect::<Vec<_>>();
        let style_definitions = project
            .styles
            .iter()
            .map(|definition| {
                (
                    stable_id_string(definition.id.as_bytes()),
                    definition.clone(),
                )
            })
            .collect();
        Self {
            keybindings: Default::default(),
            shortcut_recording: None,
            shortcut_error: None,
            shortcut_query: String::new(),
            shortcuts_busy: false,
            ui_zoom_percent: 100,
            appearance,
            dictionaries: DictionarySettingsState::from_project(project),
            metadata_definitions,
            metadata_order,
            new_metadata_field: None,
            style_definitions,
            style_order,
            style_property_drafts: BTreeMap::new(),
            selected_detail: None,
            selected_category: SettingsCategory::Appearance,
            metadata_drag_source: None,
            metadata_drag_target: None,
        }
    }

    pub const fn appearance_choices(&self) -> [AppearanceMode; 3] {
        [
            AppearanceMode::System,
            AppearanceMode::Light,
            AppearanceMode::Dark,
        ]
    }

    pub const fn appearance(&self) -> AppearanceMode {
        self.appearance
    }

    pub const fn appearance_is_outside_project_undo_save_and_history(&self) -> bool {
        true
    }

    pub fn categories(&self) -> [SettingsCategoryItem; 4] {
        [
            SettingsCategory::Appearance,
            SettingsCategory::AiAssistant,
            SettingsCategory::Shortcuts,
            SettingsCategory::Dictionaries,
        ]
        .map(|category| SettingsCategoryItem {
            category,
            label: category.label(),
            selected: self.selected_category == category,
        })
    }

    pub fn dictionaries(&self) -> &DictionarySettingsState {
        &self.dictionaries
    }

    pub fn metadata_fields(&self) -> Vec<MetadataFieldSummary<'_>> {
        self.metadata_order
            .iter()
            .filter_map(|id| {
                self.metadata_definitions
                    .get(id)
                    .map(|field| MetadataFieldSummary {
                        id,
                        label: &field.label,
                        description: field.description.as_deref(),
                        default_value: field.default_value.as_deref(),
                        visible_on_cards: field.visible_on_cards,
                        applicability: field.applicability,
                        text_kind: field.text_kind,
                    })
            })
            .collect()
    }

    pub(crate) fn resolved_style_properties(&self, id: &str) -> parchmint_domain::StyleProperties {
        let catalog = parchmint_domain::StyleCatalog::from_definitions(
            self.style_definitions.values().cloned(),
        );
        catalog
            .ok()
            .and_then(|catalog| {
                parchmint_editor_api::style_id_from_canonical(id)
                    .map(|id| catalog.resolved_properties(id))
            })
            .unwrap_or_default()
    }

    pub fn styles(&self) -> Vec<StyleSummary<'_>> {
        self.style_order
            .iter()
            .filter_map(|id| {
                let definition = self.style_definitions.get(id)?;
                Some(StyleSummary {
                    id,
                    display_name: &definition.display_name,
                    role: definition.role,
                    inherits: definition.inherits.as_ref().and_then(|parent| {
                        self.style_order
                            .iter()
                            .find(|candidate| {
                                self.style_definitions
                                    .get(*candidate)
                                    .is_some_and(|style| style.id == *parent)
                            })
                            .map(String::as_str)
                    }),
                    properties: &definition.properties,
                })
            })
            .collect()
    }

    pub fn style_property_draft(&self, style_id: &str, property: StyleProperty) -> Option<&str> {
        self.style_property_drafts
            .get(&(style_id.to_owned(), property))
            .map(String::as_str)
    }

    pub fn selected_detail(&self) -> Option<&SettingsDetail> {
        self.selected_detail.as_ref()
    }

    pub const fn selected_category(&self) -> SettingsCategory {
        self.selected_category
    }

    pub fn metadata_drag_source(&self) -> Option<&str> {
        self.metadata_drag_source.as_deref()
    }

    pub const fn metadata_drag_target(&self) -> Option<(usize, bool)> {
        self.metadata_drag_target
    }

    pub fn metadata_field(&self, id: &str) -> Option<MetadataFieldSummary<'_>> {
        self.metadata_definitions
            .get_key_value(id)
            .map(|(id, field)| MetadataFieldSummary {
                id,
                label: &field.label,
                description: field.description.as_deref(),
                default_value: field.default_value.as_deref(),
                visible_on_cards: field.visible_on_cards,
                applicability: field.applicability,
                text_kind: field.text_kind,
            })
    }

    /// The local name being entered for a new metadata field, if field
    /// creation is active. This draft deliberately has no project ID yet.
    pub fn new_metadata_field_label(&self) -> Option<&str> {
        self.new_metadata_field
            .as_ref()
            .map(|field| field.label.as_str())
    }

    pub fn style(&self, id: &str) -> Option<StyleSummary<'_>> {
        self.styles().into_iter().find(|style| style.id == id)
    }
}

/// One streamed search result suitable for grouping and navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalSearchResult {
    pub document_id: String,
    pub match_id: String,
    pub prefix: String,
    pub matching_text: String,
    pub suffix: String,
    pub indexed_revision: u64,
}

impl GlobalSearchResult {
    pub fn is_replaceable(&self) -> bool {
        let parts = self.match_id.split(':').collect::<Vec<_>>();
        parts.len() == 6 && parts[0] == self.document_id && parts[2] == "Body"
    }
}

/// Fixed-height rows keep search virtualization aligned with the rendered list,
/// including document headings. Match indices refer to the complete result set.
#[derive(Debug, Clone)]
pub(crate) enum GlobalSearchRow<'a> {
    Document {
        document_id: &'a str,
        matches: usize,
    },
    Match(usize),
}

pub(crate) const SEARCH_ROW_HEIGHT: f32 = 44.0;
pub(crate) const SEARCH_WINDOW_ROWS: usize = 80;

/// Global Search sidebar state.
#[derive(Debug, Clone, Default)]
pub struct GlobalSearchState {
    outgoing: Option<(Box<GlobalSearchState>, crate::motion::Disclosure)>,
    result_positions: crate::motion::Positions,
    query: String,
    replacement: String,
    replace_visible: bool,
    case_sensitive: bool,
    whole_word: bool,
    results: Vec<GlobalSearchResult>,
    groups: BTreeMap<String, Vec<usize>>,
    collapsed: BTreeSet<String>,
    disclosures: BTreeMap<String, crate::motion::Disclosure>,
    query_generation: u64,
    complete: bool,
    error: Option<String>,
    scroll_offset: f32,
    active_match_id: Option<String>,
}

impl GlobalSearchState {
    pub const fn has_explicit_return_to_explorer(&self) -> bool {
        true
    }

    pub const fn searches_entire_project(&self) -> bool {
        true
    }

    pub const fn has_scope_selector(&self) -> bool {
        false
    }

    pub const fn results_stream(&self) -> bool {
        true
    }

    pub const fn results_are_virtualized(&self) -> bool {
        true
    }

    pub const fn results_are_grouped_by_document(&self) -> bool {
        true
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub const fn replace_visible(&self) -> bool {
        self.replace_visible
    }

    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    pub const fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    pub const fn whole_word(&self) -> bool {
        self.whole_word
    }

    pub fn results(&self) -> &[GlobalSearchResult] {
        &self.results
    }

    pub(crate) fn is_collapsed(&self, document: &str) -> bool {
        self.disclosures.get(document).map_or_else(
            || self.collapsed.contains(document),
            |motion| !motion.visible(),
        )
    }

    pub(crate) fn disclosure(&self, document: &str) -> Option<crate::motion::Disclosure> {
        self.disclosures.get(document).cloned()
    }

    pub fn document_count(&self) -> usize {
        self.groups.len()
    }

    pub(crate) const fn scroll_offset(&self) -> f32 {
        self.scroll_offset
    }

    pub(crate) fn outgoing(&self) -> Option<(&GlobalSearchState, crate::motion::Disclosure)> {
        self.outgoing
            .as_ref()
            .map(|(state, motion)| (state.as_ref(), motion.clone()))
    }
    pub(crate) fn result_positions(&self) -> crate::motion::Positions {
        self.result_positions.clone()
    }

    fn begin_query(&mut self) {
        let outgoing = self.outgoing.take();
        if crate::motion::enabled() && !self.results.is_empty() {
            let previous = Box::new(self.clone());
            let mut exit = crate::motion::Disclosure::new(true);
            exit.set(false);
            self.outgoing = Some((previous, exit));
        } else if crate::motion::enabled() {
            // Typing another character while the next result set is pending
            // must not remove the already departing snapshot prematurely.
            self.outgoing = outgoing;
        }

        self.query_generation = self.query_generation.saturating_add(1);
        self.result_positions = crate::motion::Positions::default();
        self.results.clear();
        self.groups.clear();
        self.disclosures.clear();
        self.scroll_offset = 0.0;
        self.complete = false;
        self.error = None;
        self.active_match_id = None;
    }

    fn append_results(&mut self, results: Vec<GlobalSearchResult>) {
        for result in results {
            let index = self.results.len();
            if let Some(matches) = self.groups.get_mut(&result.document_id) {
                matches.push(index);
            } else {
                self.groups.insert(result.document_id.clone(), vec![index]);
            }
            self.results.push(result);
        }
    }

    fn row_count(&self) -> usize {
        self.groups
            .iter()
            .map(|(id, matches)| {
                1 + if self.collapsed.contains(id) {
                    0
                } else {
                    matches.len()
                }
            })
            .sum()
    }

    pub(crate) fn windowed_rows(&self) -> impl Iterator<Item = GlobalSearchRow<'_>> {
        let mut skip = self.result_window_start();
        self.groups
            .iter()
            .flat_map(move |(document_id, matches)| {
                // Skip whole groups by size, then slice directly to the first
                // match. Scrolling never walks all preceding matches.
                let visible = if self.collapsed.contains(document_id) {
                    &matches[..0]
                } else {
                    &matches[..]
                };
                let start = skip.min(visible.len() + 1);
                skip = skip.saturating_sub(visible.len() + 1);
                let heading = (start == 0).then_some(GlobalSearchRow::Document {
                    document_id,
                    matches: matches.len(),
                });
                heading.into_iter().chain(
                    visible[start.saturating_sub(1)..]
                        .iter()
                        .copied()
                        .map(GlobalSearchRow::Match),
                )
            })
            .take(SEARCH_WINDOW_ROWS)
    }

    /// The result most recently routed into the focused authoring view.
    pub fn active_match_id(&self) -> Option<&str> {
        self.active_match_id.as_deref()
    }

    pub fn windowed_results(&self) -> impl Iterator<Item = &GlobalSearchResult> {
        self.windowed_rows().filter_map(|row| match row {
            GlobalSearchRow::Match(index) => Some(&self.results[index]),
            GlobalSearchRow::Document { .. } => None,
        })
    }

    pub fn result_window_start(&self) -> usize {
        let mut offset = self.scroll_offset.max(0.0);
        let mut skipped = 0;
        for (document, matches) in &self.groups {
            if offset < SEARCH_ROW_HEIGHT {
                return skipped;
            }
            offset -= SEARCH_ROW_HEIGHT;
            skipped += 1;
            if self.collapsed.contains(document) {
                continue;
            }
            let height = SEARCH_ROW_HEIGHT
                * self
                    .disclosures
                    .get(document)
                    .map_or(1.0, |motion| motion.visible_fraction());
            let count = if height > 0.0 {
                ((offset / height) as usize).min(matches.len())
            } else {
                matches.len()
            };
            skipped += count;
            offset -= count as f32 * height;
            if count < matches.len() {
                return skipped;
            }
        }
        skipped.min(self.row_count().saturating_sub(1))
    }

    fn height_before_rows(&self, mut count: usize) -> f32 {
        let mut height = 0.0;
        for (document, matches) in &self.groups {
            if count == 0 {
                break;
            }
            height += SEARCH_ROW_HEIGHT;
            count -= 1;
            if self.collapsed.contains(document) {
                continue;
            }
            let taken = count.min(matches.len());
            height += taken as f32
                * SEARCH_ROW_HEIGHT
                * self
                    .disclosures
                    .get(document)
                    .map_or(1.0, |motion| motion.visible_fraction());
            count -= taken;
        }
        height
    }

    /// Keep virtualized space on the same timeline as mounted match rows.
    /// Static spans coalesce, so one disclosure never mounts all its matches.
    pub(crate) fn padding_segments(
        &self,
        start: usize,
        end: usize,
    ) -> Vec<(f32, Option<(String, crate::motion::Disclosure)>)> {
        let mut segments = Vec::new();
        let mut ordinal: usize = 0;
        let mut fixed = 0.0;
        for (document, matches) in &self.groups {
            if ordinal >= start && ordinal < end {
                fixed += SEARCH_ROW_HEIGHT;
            }
            ordinal += 1;
            if self.collapsed.contains(document) {
                continue;
            }
            let next = ordinal.saturating_add(matches.len());
            let count = next.min(end).saturating_sub(ordinal.max(start));
            if count > 0 {
                if let Some(motion) = self.disclosures.get(document) {
                    if fixed > 0.0 {
                        segments.push((fixed, None));
                        fixed = 0.0;
                    }
                    segments.push((
                        count as f32 * SEARCH_ROW_HEIGHT,
                        Some((document.clone(), motion.clone())),
                    ));
                } else {
                    fixed += count as f32 * SEARCH_ROW_HEIGHT;
                }
            }
            ordinal = next;
            if ordinal >= end {
                break;
            }
        }
        if fixed > 0.0 {
            segments.push((fixed, None));
        }
        segments
    }

    pub fn result_window_bottom_padding(&self) -> f32 {
        (self.height_before_rows(usize::MAX)
            - self.height_before_rows(
                self.result_window_start()
                    .saturating_add(SEARCH_WINDOW_ROWS),
            ))
        .max(0.0)
    }

    pub const fn query_generation(&self) -> u64 {
        self.query_generation
    }

    pub const fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// Three-state hierarchy controls used by replacement review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementCheckState {
    Selected,
    Unselected,
    Indeterminate,
}

#[derive(Debug, Clone)]
struct ReplacementNode {
    children: Vec<String>,
    included: bool,
    result: Option<GlobalSearchResult>,
    issue: Option<String>,
}

/// A flattened, accessible row in the replacement-review hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementPreviewRowKind {
    AllMatches,
    Document,
    Match,
}

/// Read-only data used to render one replacement-review row.
#[derive(Debug, Clone, Copy)]
pub struct ReplacementPreviewRow<'a> {
    pub node_id: &'a str,
    pub kind: ReplacementPreviewRowKind,
    pub depth: usize,
    pub check_state: ReplacementCheckState,
    pub document_id: Option<&'a str>,
    pub prefix: Option<&'a str>,
    pub matching_text: Option<&'a str>,
    pub suffix: Option<&'a str>,
    pub indexed_revision: Option<u64>,
    pub issue: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplacementPreviewValidation {
    Draft,
    Validating,
    Ready,
    Failed(String),
}

/// Hierarchy-shaped global replacement preview.
#[derive(Debug, Clone)]
pub struct ReplacementPreviewState {
    open: bool,
    nodes: BTreeMap<String, ReplacementNode>,
    captured_project_revision: u64,
    captured_query_generation: u64,
    validation: ReplacementPreviewValidation,
}

impl ReplacementPreviewState {
    fn fixture() -> Self {
        Self {
            open: false,
            nodes: BTreeMap::from([
                (
                    "manuscript".to_owned(),
                    ReplacementNode {
                        children: vec!["chapter-one".to_owned(), "chapter-two".to_owned()],
                        included: true,
                        result: None,
                        issue: None,
                    },
                ),
                (
                    "chapter-one".to_owned(),
                    ReplacementNode {
                        children: vec![
                            "chapter-one-match-1".to_owned(),
                            "chapter-one-match-2".to_owned(),
                        ],
                        included: true,
                        result: None,
                        issue: None,
                    },
                ),
                (
                    "chapter-two".to_owned(),
                    ReplacementNode {
                        children: vec!["chapter-two-match-1".to_owned()],
                        included: false,
                        result: None,
                        issue: None,
                    },
                ),
                (
                    "chapter-one-match-1".to_owned(),
                    ReplacementNode {
                        children: Vec::new(),
                        included: true,
                        result: Some(GlobalSearchResult {
                            document_id: "chapter-one".to_owned(),
                            match_id: "chapter-one-match-1".to_owned(),
                            prefix: "beside the ".to_owned(),
                            matching_text: "river".to_owned(),
                            suffix: ", the path".to_owned(),
                            indexed_revision: 1,
                        }),
                        issue: None,
                    },
                ),
                (
                    "chapter-one-match-2".to_owned(),
                    ReplacementNode {
                        children: Vec::new(),
                        included: true,
                        result: Some(GlobalSearchResult {
                            document_id: "chapter-one".to_owned(),
                            match_id: "chapter-one-match-2".to_owned(),
                            prefix: "the ".to_owned(),
                            matching_text: "river".to_owned(),
                            suffix: " turned north".to_owned(),
                            indexed_revision: 1,
                        }),
                        issue: None,
                    },
                ),
                (
                    "chapter-two-match-1".to_owned(),
                    ReplacementNode {
                        children: Vec::new(),
                        included: false,
                        result: Some(GlobalSearchResult {
                            document_id: "chapter-two".to_owned(),
                            match_id: "chapter-two-match-1".to_owned(),
                            prefix: "a ".to_owned(),
                            matching_text: "river".to_owned(),
                            suffix: " below".to_owned(),
                            indexed_revision: 1,
                        }),
                        issue: None,
                    },
                ),
            ]),
            captured_project_revision: 1,
            captured_query_generation: 0,
            validation: ReplacementPreviewValidation::Draft,
        }
    }

    fn prepare(
        &mut self,
        results: &[GlobalSearchResult],
        captured_project_revision: u64,
        captured_query_generation: u64,
    ) {
        let mut documents = BTreeMap::<String, Vec<GlobalSearchResult>>::new();
        for result in results.iter().filter(|result| result.is_replaceable()) {
            documents
                .entry(result.document_id.clone())
                .or_default()
                .push(result.clone());
        }
        self.nodes.clear();
        let document_ids = documents.keys().cloned().collect::<Vec<_>>();
        self.nodes.insert(
            "all-matches".to_owned(),
            ReplacementNode {
                children: document_ids.clone(),
                included: true,
                result: None,
                issue: None,
            },
        );
        for (document, matches) in documents {
            let match_ids = matches
                .iter()
                .map(|result| result.match_id.clone())
                .collect();
            self.nodes.insert(
                document,
                ReplacementNode {
                    children: match_ids,
                    included: true,
                    result: None,
                    issue: None,
                },
            );
            for result in matches {
                self.nodes.insert(
                    result.match_id.clone(),
                    ReplacementNode {
                        children: Vec::new(),
                        included: true,
                        result: Some(result),
                        issue: None,
                    },
                );
            }
        }
        self.captured_project_revision = captured_project_revision;
        self.captured_query_generation = captured_query_generation;
        self.validation = ReplacementPreviewValidation::Validating;
    }

    pub const fn uses_middle_pane(&self) -> bool {
        self.open
    }

    pub fn check_state(&self, node_id: &str) -> ReplacementCheckState {
        let Some(node) = self.nodes.get(node_id) else {
            return ReplacementCheckState::Unselected;
        };
        if node.children.is_empty() {
            return if node.included {
                ReplacementCheckState::Selected
            } else {
                ReplacementCheckState::Unselected
            };
        }
        let states = node
            .children
            .iter()
            .map(|child| self.check_state(child))
            .collect::<Vec<_>>();
        if states
            .iter()
            .all(|state| *state == ReplacementCheckState::Selected)
        {
            ReplacementCheckState::Selected
        } else if states
            .iter()
            .all(|state| *state == ReplacementCheckState::Unselected)
        {
            ReplacementCheckState::Unselected
        } else {
            ReplacementCheckState::Indeterminate
        }
    }

    pub const fn requires_revision_revalidation(&self) -> bool {
        true
    }

    pub const fn captured_project_revision(&self) -> u64 {
        self.captured_project_revision
    }

    pub const fn captured_query_generation(&self) -> u64 {
        self.captured_query_generation
    }

    pub fn validation_error(&self) -> Option<&str> {
        match &self.validation {
            ReplacementPreviewValidation::Failed(error) => Some(error),
            ReplacementPreviewValidation::Draft
            | ReplacementPreviewValidation::Validating
            | ReplacementPreviewValidation::Ready => None,
        }
    }

    pub const fn is_validating(&self) -> bool {
        matches!(self.validation, ReplacementPreviewValidation::Validating)
    }

    pub const fn is_revalidated(&self) -> bool {
        matches!(self.validation, ReplacementPreviewValidation::Ready)
    }

    pub fn can_apply(&self, project_revision: u64) -> bool {
        self.is_revalidated()
            && self.captured_project_revision == project_revision
            && !self.included_match_ids().is_empty()
    }

    pub fn results(&self) -> Vec<GlobalSearchResult> {
        self.nodes
            .values()
            .filter_map(|node| node.result.clone())
            .collect()
    }

    pub fn rows(&self) -> Vec<ReplacementPreviewRow<'_>> {
        let mut check_states = BTreeMap::new();
        self.collect_check_states("all-matches", &mut check_states);
        let mut rows = Vec::new();
        self.append_rows(
            "all-matches",
            0,
            ReplacementPreviewRowKind::AllMatches,
            &check_states,
            &mut rows,
        );
        rows
    }

    fn collect_check_states<'a>(
        &'a self,
        node_id: &'a str,
        states: &mut BTreeMap<&'a str, ReplacementCheckState>,
    ) -> ReplacementCheckState {
        let Some(node) = self.nodes.get(node_id) else {
            return ReplacementCheckState::Unselected;
        };
        let state = if node.children.is_empty() {
            if node.included {
                ReplacementCheckState::Selected
            } else {
                ReplacementCheckState::Unselected
            }
        } else {
            let mut selected = false;
            let mut unselected = false;
            for child in &node.children {
                match self.collect_check_states(child, states) {
                    ReplacementCheckState::Selected => selected = true,
                    ReplacementCheckState::Unselected => unselected = true,
                    ReplacementCheckState::Indeterminate => {
                        selected = true;
                        unselected = true;
                    }
                }
            }
            match (selected, unselected) {
                (true, false) => ReplacementCheckState::Selected,
                (false, true) => ReplacementCheckState::Unselected,
                _ => ReplacementCheckState::Indeterminate,
            }
        };
        states.insert(node_id, state);
        state
    }

    fn append_rows<'a>(
        &'a self,
        node_id: &'a str,
        depth: usize,
        kind: ReplacementPreviewRowKind,
        check_states: &BTreeMap<&str, ReplacementCheckState>,
        rows: &mut Vec<ReplacementPreviewRow<'a>>,
    ) {
        let Some(node) = self.nodes.get(node_id) else {
            return;
        };
        let result = node.result.as_ref();
        rows.push(ReplacementPreviewRow {
            node_id,
            kind,
            depth,
            check_state: check_states[node_id],
            document_id: result.map(|result| result.document_id.as_str()),
            prefix: result.map(|result| result.prefix.as_str()),
            matching_text: result.map(|result| result.matching_text.as_str()),
            suffix: result.map(|result| result.suffix.as_str()),
            indexed_revision: result.map(|result| result.indexed_revision),
            issue: node.issue.as_deref(),
        });
        for child in &node.children {
            self.append_rows(
                child,
                depth + 1,
                if self
                    .nodes
                    .get(child)
                    .is_some_and(|child| child.children.is_empty())
                {
                    ReplacementPreviewRowKind::Match
                } else {
                    ReplacementPreviewRowKind::Document
                },
                check_states,
                rows,
            );
        }
    }

    pub fn included_match_ids(&self) -> Vec<&str> {
        self.nodes
            .iter()
            .filter(|(_, node)| node.children.is_empty() && node.included)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    fn set_included(&mut self, node_id: &str, included: bool) {
        let Some(children) = self.nodes.get(node_id).map(|node| node.children.clone()) else {
            return;
        };
        if children.is_empty() {
            if let Some(node) = self.nodes.get_mut(node_id) {
                node.included = included;
                node.issue = None;
            }
            self.validation = ReplacementPreviewValidation::Draft;
            return;
        }
        for child in children {
            self.set_included(&child, included);
        }
        self.validation = ReplacementPreviewValidation::Draft;
    }

    fn mark_ready(&mut self, captured_project_revision: u64) {
        self.captured_project_revision = captured_project_revision;
        self.validation = ReplacementPreviewValidation::Ready;
    }

    fn mark_failed(&mut self, error: String) {
        for node in self.nodes.values_mut() {
            if node.children.is_empty() && node.included {
                node.issue = Some(error.clone());
            }
        }
        self.validation = ReplacementPreviewValidation::Failed(error);
    }

    fn close(&mut self) {
        self.open = false;
        self.validation = ReplacementPreviewValidation::Draft;
    }
}

/// The explicit target captured when a History restore is confirmed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum HistoryRestoreScope {
    EntireProject,
    Document { document_id: String },
}

/// A project modal with the context required by its controls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectModal {
    CommentThread {
        thread_id: String,
    },
    ManageSettings(SettingsCategory),
    SaveBeforeClosing {
        pane: EditorPane,
        document_id: String,
        node_id: String,
        title: String,
    },
    FileDraft {
        node_id: String,
        title: String,
        parent_id: String,
    },
    HistoryRestore {
        checkpoint_id: String,
        checkpoint_label: String,
        affected_summary: String,
        scope: HistoryRestoreScope,
    },
    HistoryRestoring {
        scope: HistoryRestoreScope,
    },
    DeleteMetadataField {
        field_id: String,
    },
    DeleteStyle {
        style_id: String,
    },
    ReinitializeHistory,
    /// A user-facing failure. Technical detail remains in the local debug log
    /// so that a backend implementation cannot accidentally expose internals.
    Error {
        title: String,
        detail: String,
    },
}

/// Authoritative category reported for a History checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryCheckpointCategory {
    Autosave,
    ExplicitSave,
    StructuralChange,
    NamedSnapshot,
    Restoration,
    Combined,
}

impl HistoryCheckpointCategory {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Autosave => "Automatic save",
            Self::ExplicitSave => "Saved project",
            Self::StructuralChange => "Project change",
            Self::NamedSnapshot => "Named snapshot",
            Self::Restoration => "Restoration",
            Self::Combined => "Combined checkpoint",
        }
    }
}

/// A checkpoint row projected from the History service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCheckpointRow {
    pub checkpoint_id: String,
    pub sequence: u64,
    pub category: HistoryCheckpointCategory,
    pub affected_document_ids: Vec<String>,
    pub name: Option<String>,
    pub recorded_at_unix_millis: Option<u64>,
}

impl HistoryCheckpointRow {
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| self.category.label().to_owned())
    }

    /// Deterministic display summary for the authoritative affected-document
    /// IDs reported by History.
    pub fn affected_summary(&self) -> String {
        match self.affected_document_ids.len() {
            0 => "No documents".to_owned(),
            1 => "1 document".to_owned(),
            count => format!("{count} documents"),
        }
    }

    pub const fn recorded_at_unix_millis(&self) -> Option<u64> {
        self.recorded_at_unix_millis
    }
}

/// The manifest and optional exact document content for a selected checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPreviewData {
    pub checkpoint: HistoryCheckpointRow,
    pub resource_paths: Vec<String>,
    pub project_changes: Option<Vec<HistoryComparison>>,
    pub document: Option<HistoryDocumentPreview>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryDocumentPreview {
    pub document_id: String,
    pub canonical_path: String,
    pub semantic: SemanticDocument,
}

/// Current-document facts that can safely be shown beside a checkpoint
/// manifest. The checkpoint body stays unavailable until History exposes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCurrentDocument {
    pub document_id: String,
    pub title: String,
    pub body: String,
    pub semantic: SemanticDocument,
}

/// How one aligned before/after row changed between a checkpoint and the
/// current canonical semantic document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryComparisonLineKind {
    Unchanged,
    Added,
    Removed,
    Modified,
}

/// How one text span participates in a comparison row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryComparisonSpanKind {
    Unchanged,
    Added,
    Removed,
}

/// One contiguous text span within a comparison line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryComparisonSpan {
    pub kind: HistoryComparisonSpanKind,
    pub text: String,
}

/// One numbered line on either side of a History comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryComparisonTextLine {
    pub line_number: usize,
    pub spans: Vec<HistoryComparisonSpan>,
}

/// One aligned, line-numbered checkpoint/current comparison row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryComparisonLine {
    pub kind: HistoryComparisonLineKind,
    pub before: Option<HistoryComparisonTextLine>,
    pub after: Option<HistoryComparisonTextLine>,
}

/// Deterministic counts derived from the typed comparison rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryChangeSummary {
    pub added_lines: usize,
    pub removed_lines: usize,
    pub modified_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryHeading {
    pub id: String,
    pub before_title: Option<String>,
    pub title: Option<String>,
    pub group: bool,
    pub order: usize,
}

/// Read-only comparison of one exact checkpoint document with its loaded
/// current counterpart. It carries no mutation or persistence semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryComparison {
    pub path: Vec<HistoryHeading>,
    pub checkpoint_id: String,
    pub document_id: String,
    pub document_title: String,
    pub lines: Vec<HistoryComparisonLine>,
}

impl HistoryComparison {
    pub fn change_summary(&self) -> HistoryChangeSummary {
        self.lines
            .iter()
            .fold(HistoryChangeSummary::default(), |mut summary, line| {
                match line.kind {
                    HistoryComparisonLineKind::Added => summary.added_lines += 1,
                    HistoryComparisonLineKind::Removed => summary.removed_lines += 1,
                    HistoryComparisonLineKind::Modified => summary.modified_lines += 1,
                    HistoryComparisonLineKind::Unchanged => {}
                }
                summary
            })
    }

    /// Returns the current document's word-count change relative to the
    /// checkpoint. This is derived from the already-loaded comparison rows;
    /// it never triggers a checkpoint load or a second diff operation.
    pub fn word_count_delta(&self) -> i64 {
        let checkpoint_words = self
            .lines
            .iter()
            .filter_map(|line| line.before.as_ref())
            .map(comparison_line_word_count)
            .sum::<usize>();
        let current_words = self
            .lines
            .iter()
            .filter_map(|line| line.after.as_ref())
            .map(comparison_line_word_count)
            .sum::<usize>();
        i64::try_from(current_words).unwrap_or(i64::MAX)
            - i64::try_from(checkpoint_words).unwrap_or(i64::MAX)
    }
}

fn comparison_line_word_count(line: &HistoryComparisonTextLine) -> usize {
    line.spans
        .iter()
        .flat_map(|span| span.text.chars())
        .fold((0, false), |(count, in_word), character| {
            let next_in_word = !character.is_whitespace();
            (count + usize::from(next_in_word && !in_word), next_in_word)
        })
        .0
}

/// History list/detail presentation facts.
#[derive(Debug, Clone, Default)]
pub struct HistoryState {
    checkpoints: Vec<HistoryCheckpointRow>,
    timeline_layout: RefCell<Option<HistoryTimelineLayout>>,
    active_document_filter: Option<String>,
    pub(crate) group_filter: Option<String>,
    selected_checkpoint_id: Option<String>,
    selected_original: bool,
    preview: Option<HistoryPreviewData>,
    current_document: Option<HistoryCurrentDocument>,
    comparison: Option<HistoryComparison>,
    named_snapshot_draft: String,
    creating_named_snapshot: bool,
    error: Option<String>,
    next_cursor: Option<String>,
    loading_more: bool,
    scroll_offset: f32,
    maintenance: HistoryMaintenanceStatus,
    maintenance_message: Option<String>,
    pub(crate) collapsed_sections: BTreeSet<String>,
}

pub(crate) const HISTORY_CHECKPOINT_ROW_HEIGHT: f32 = 72.0;
pub(crate) const HISTORY_TIMELINE_DIVIDER_HEIGHT: f32 = 1.0;
pub(crate) const HISTORY_TIMELINE_HEADING_HEIGHT: f32 = 20.0;
const HISTORY_CHECKPOINT_WINDOW_SIZE: usize = 60;

#[derive(Debug, Clone, Default)]
struct HistoryTimelineLayout {
    visible_indices: Vec<usize>,
    /// Cumulative row extents. The first element is always zero.
    prefix_heights: Vec<f32>,
    headings: Vec<Option<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct HistoryCheckpointWindow {
    pub start: usize,
    pub end: usize,
    pub top_padding: f32,
    pub bottom_padding: f32,
}

impl HistoryState {
    const WRITING_SESSION_GAP_MILLIS: u64 = 30 * 60 * 1_000;

    pub const fn is_virtualized(&self) -> bool {
        true
    }

    pub const fn comparison_is_side_by_side(&self) -> bool {
        true
    }

    pub const fn has_separate_preview_button(&self) -> bool {
        false
    }

    pub fn checkpoints(&self) -> &[HistoryCheckpointRow] {
        &self.checkpoints
    }

    pub fn visible_checkpoints(&self) -> impl Iterator<Item = &HistoryCheckpointRow> {
        self.checkpoints.iter().filter(|checkpoint| {
            self.active_document_filter
                .as_ref()
                .is_none_or(|document_id| {
                    checkpoint.category == HistoryCheckpointCategory::NamedSnapshot
                        || checkpoint
                            .affected_document_ids
                            .iter()
                            .any(|affected| affected == document_id)
                })
        })
    }

    pub fn windowed_checkpoints(&self) -> impl Iterator<Item = &HistoryCheckpointRow> {
        self.timeline_window()
            .checkpoints
            .into_iter()
            .map(|(row, _)| row)
    }

    /// A concise date/session heading for a checkpoint at the start of a
    /// writing session. The comparison intentionally uses only persisted
    /// wall-clock metadata; old checkpoints remain in an honest legacy group.
    pub fn timeline_heading(&self, checkpoint_id: &str) -> Option<String> {
        self.ensure_timeline_layout();
        let layout = self.timeline_layout.borrow();
        let layout = layout.as_ref()?;
        layout
            .visible_indices
            .iter()
            .position(|index| self.checkpoints[*index].checkpoint_id == checkpoint_id)
            .and_then(|index| layout.headings[index].clone())
    }

    #[cfg(test)]
    pub(crate) fn checkpoint_window(&self) -> HistoryCheckpointWindow {
        let (window, _) = self.timeline_window_parts();
        window
    }

    /// Returns the mounted timeline rows with their precomputed session headings.
    /// The cached layout is rebuilt only when checkpoints or their document filter change.
    pub(crate) fn timeline_window(&self) -> HistoryTimelineWindow<'_> {
        let (window, indices) = self.timeline_window_parts();
        let layout = self.timeline_layout.borrow();
        let layout = layout.as_ref().expect("timeline layout was built");
        let checkpoints = indices
            .into_iter()
            .map(|visible_index| {
                let checkpoint_index = layout.visible_indices[visible_index];
                (
                    &self.checkpoints[checkpoint_index],
                    layout.headings[visible_index].clone(),
                )
            })
            .collect();
        HistoryTimelineWindow {
            window,
            checkpoints,
        }
    }

    fn timeline_window_parts(&self) -> (HistoryCheckpointWindow, std::ops::Range<usize>) {
        self.ensure_timeline_layout();
        let layout = self.timeline_layout.borrow();
        let layout = layout.as_ref().expect("timeline layout was built");
        let scroll_offset = self.scroll_offset.max(0.0);
        let start = layout
            .prefix_heights
            .partition_point(|height| *height <= scroll_offset)
            .saturating_sub(1)
            .min(layout.visible_indices.len());
        let end = start
            .saturating_add(HISTORY_CHECKPOINT_WINDOW_SIZE)
            .min(layout.visible_indices.len());
        let top_padding = layout.prefix_heights[start];
        let total_height = *layout.prefix_heights.last().unwrap_or(&0.0);
        let visible_height = layout.prefix_heights[end] - top_padding;
        (
            HistoryCheckpointWindow {
                start,
                end,
                top_padding,
                bottom_padding: (total_height - top_padding - visible_height).max(0.0),
            },
            start..end,
        )
    }

    fn invalidate_timeline_layout(&self) {
        *self.timeline_layout.borrow_mut() = None;
    }

    fn ensure_timeline_layout(&self) {
        if self.timeline_layout.borrow().is_some() {
            return;
        }
        let mut visible_indices = Vec::new();
        let mut prefix_heights = vec![0.0];
        let mut headings = Vec::new();
        let mut previous: Option<&HistoryCheckpointRow> = None;
        for (index, checkpoint) in self.checkpoints.iter().enumerate() {
            if !self
                .active_document_filter
                .as_ref()
                .is_none_or(|document_id| {
                    checkpoint.category == HistoryCheckpointCategory::NamedSnapshot
                        || checkpoint
                            .affected_document_ids
                            .iter()
                            .any(|affected| affected == document_id)
                })
            {
                continue;
            }
            let heading = starts_writing_session(previous, checkpoint).then(|| {
                checkpoint
                    .recorded_at_unix_millis
                    .map_or_else(|| "Earlier versions".to_owned(), writing_session_label)
            });
            let extent = history_checkpoint_extent(previous, checkpoint);
            visible_indices.push(index);
            headings.push(heading);
            prefix_heights.push(prefix_heights.last().copied().unwrap_or_default() + extent);
            previous = Some(checkpoint);
        }
        *self.timeline_layout.borrow_mut() = Some(HistoryTimelineLayout {
            visible_indices,
            prefix_heights,
            headings,
        });
    }

    pub fn active_document_filter(&self) -> Option<&str> {
        self.active_document_filter.as_deref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn selected_checkpoint_id(&self) -> Option<&str> {
        self.selected_checkpoint_id.as_deref()
    }

    pub(crate) fn is_original_selected(&self) -> bool {
        self.selected_original
    }

    pub fn preview(&self) -> Option<&HistoryPreviewData> {
        self.preview.as_ref()
    }

    pub fn current_document(&self) -> Option<&HistoryCurrentDocument> {
        self.current_document.as_ref()
    }

    /// Returns the comparison built by the background History preview task.
    pub fn comparison(&self) -> Option<&HistoryComparison> {
        self.comparison.as_ref()
    }

    pub fn named_snapshot_draft(&self) -> &str {
        &self.named_snapshot_draft
    }

    pub const fn is_creating_named_snapshot(&self) -> bool {
        self.creating_named_snapshot
    }

    pub fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }

    pub const fn is_loading_more(&self) -> bool {
        self.loading_more
    }

    pub fn maintenance(&self) -> &HistoryMaintenanceStatus {
        &self.maintenance
    }

    pub fn maintenance_message(&self) -> Option<&str> {
        self.maintenance_message.as_deref()
    }
}

pub(crate) struct HistoryTimelineWindow<'a> {
    pub window: HistoryCheckpointWindow,
    pub checkpoints: Vec<(&'a HistoryCheckpointRow, Option<String>)>,
}

fn history_checkpoint_extent(
    previous: Option<&HistoryCheckpointRow>,
    checkpoint: &HistoryCheckpointRow,
) -> f32 {
    HISTORY_CHECKPOINT_ROW_HEIGHT
        + HISTORY_TIMELINE_DIVIDER_HEIGHT
        + if starts_writing_session(previous, checkpoint) {
            HISTORY_TIMELINE_HEADING_HEIGHT
        } else {
            0.0
        }
}

fn starts_writing_session(
    previous: Option<&HistoryCheckpointRow>,
    checkpoint: &HistoryCheckpointRow,
) -> bool {
    match (previous, checkpoint.recorded_at_unix_millis) {
        (None, _) => true,
        (Some(previous), Some(timestamp)) => previous
            .recorded_at_unix_millis
            .is_none_or(|newer| !same_writing_session(newer, timestamp)),
        (Some(previous), None) => previous.recorded_at_unix_millis.is_some(),
    }
}

fn same_writing_session(newer: u64, older: u64) -> bool {
    let newer_day = newer / 86_400_000;
    let older_day = older / 86_400_000;
    newer_day == older_day
        && newer.saturating_sub(older) <= HistoryState::WRITING_SESSION_GAP_MILLIS
}

fn writing_session_label(timestamp: u64) -> String {
    format!("{} · Writing session", local_version_time(timestamp))
}

pub(crate) fn local_version_time(timestamp: u64) -> String {
    i64::try_from(timestamp)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%b %-d, %Y · %-I:%M %p")
                .to_string()
        })
        .unwrap_or_else(|| "Date unavailable".to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HistoryLineEdit {
    Unchanged(String),
    Added(String),
    Removed(String),
}

pub(crate) fn compare_history_documents(
    checkpoint_id: &str,
    before: &HistoryDocumentPreview,
    after: &HistoryCurrentDocument,
) -> HistoryComparison {
    let before_text = before.semantic.plain_text();
    let after_text = after.semantic.plain_text();
    let before_lines = semantic_lines(&before.semantic, &before_text);
    let after_lines = semantic_lines(&after.semantic, &after_text);
    let edits = history_line_edits(&before_lines, &after_lines);
    HistoryComparison {
        path: Vec::new(),
        checkpoint_id: checkpoint_id.to_owned(),
        document_id: before.document_id.clone(),
        document_title: after.title.clone(),
        lines: comparison_rows(edits),
    }
}

pub(crate) fn compare_history_text(
    checkpoint_id: &str,
    title: &str,
    before: &str,
    after: &str,
) -> HistoryComparison {
    HistoryComparison {
        path: Vec::new(),
        checkpoint_id: checkpoint_id.to_owned(),
        document_id: String::new(),
        document_title: title.to_owned(),
        lines: comparison_rows(history_line_edits(
            &before.lines().collect::<Vec<_>>(),
            &after.lines().collect::<Vec<_>>(),
        )),
    }
}

fn semantic_lines<'a>(semantic: &SemanticDocument, text: &'a str) -> Vec<&'a str> {
    if semantic.blocks().is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

fn history_line_edits(before: &[&str], after: &[&str]) -> Vec<HistoryLineEdit> {
    const MAX_LCS_CELLS: usize = 100_000;
    let rows = before.len().saturating_add(1);
    let columns = after.len().saturating_add(1);
    if rows
        .checked_mul(columns)
        .is_none_or(|cells| cells > MAX_LCS_CELLS)
    {
        return bounded_history_line_edits(before, after);
    }

    let mut lengths = vec![0_usize; rows * columns];
    for before_index in (0..before.len()).rev() {
        for after_index in (0..after.len()).rev() {
            let index = before_index * columns + after_index;
            lengths[index] = if before[before_index] == after[after_index] {
                lengths[(before_index + 1) * columns + after_index + 1] + 1
            } else {
                lengths[(before_index + 1) * columns + after_index]
                    .max(lengths[before_index * columns + after_index + 1])
            };
        }
    }

    let mut edits = Vec::with_capacity(before.len().max(after.len()));
    let (mut before_index, mut after_index) = (0, 0);
    while before_index < before.len() && after_index < after.len() {
        if before[before_index] == after[after_index] {
            edits.push(HistoryLineEdit::Unchanged(before[before_index].to_owned()));
            before_index += 1;
            after_index += 1;
        } else if lengths[(before_index + 1) * columns + after_index]
            >= lengths[before_index * columns + after_index + 1]
        {
            edits.push(HistoryLineEdit::Removed(before[before_index].to_owned()));
            before_index += 1;
        } else {
            edits.push(HistoryLineEdit::Added(after[after_index].to_owned()));
            after_index += 1;
        }
    }
    edits.extend(
        before[before_index..]
            .iter()
            .map(|line| HistoryLineEdit::Removed((*line).to_owned())),
    );
    edits.extend(
        after[after_index..]
            .iter()
            .map(|line| HistoryLineEdit::Added((*line).to_owned())),
    );
    edits
}

/// Bounds memory by preserving shared ends and marking the middle changed.
fn bounded_history_line_edits(before: &[&str], after: &[&str]) -> Vec<HistoryLineEdit> {
    let prefix = before
        .iter()
        .zip(after)
        .take_while(|(before, after)| before == after)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(before, after)| before == after)
        .count();
    let mut edits = before[..prefix]
        .iter()
        .map(|line| HistoryLineEdit::Unchanged((*line).to_owned()))
        .collect::<Vec<_>>();
    edits.extend(
        before[prefix..before.len() - suffix]
            .iter()
            .map(|line| HistoryLineEdit::Removed((*line).to_owned())),
    );
    edits.extend(
        after[prefix..after.len() - suffix]
            .iter()
            .map(|line| HistoryLineEdit::Added((*line).to_owned())),
    );
    edits.extend(
        before[before.len() - suffix..]
            .iter()
            .map(|line| HistoryLineEdit::Unchanged((*line).to_owned())),
    );
    edits
}

fn comparison_rows(edits: Vec<HistoryLineEdit>) -> Vec<HistoryComparisonLine> {
    let mut rows = Vec::with_capacity(edits.len());
    let (mut before_line_number, mut after_line_number) = (1, 1);
    let mut index = 0;
    while index < edits.len() {
        if let HistoryLineEdit::Unchanged(text) = &edits[index] {
            rows.push(HistoryComparisonLine {
                kind: HistoryComparisonLineKind::Unchanged,
                before: Some(comparison_text_line(
                    before_line_number,
                    text,
                    HistoryComparisonSpanKind::Unchanged,
                )),
                after: Some(comparison_text_line(
                    after_line_number,
                    text,
                    HistoryComparisonSpanKind::Unchanged,
                )),
            });
            before_line_number += 1;
            after_line_number += 1;
            index += 1;
            continue;
        }

        let chunk_start = index;
        while index < edits.len() && !matches!(&edits[index], HistoryLineEdit::Unchanged(_)) {
            index += 1;
        }
        let removed = edits[chunk_start..index]
            .iter()
            .filter_map(|edit| match edit {
                HistoryLineEdit::Removed(text) => Some(text.as_str()),
                HistoryLineEdit::Added(_) | HistoryLineEdit::Unchanged(_) => None,
            })
            .collect::<Vec<_>>();
        let added = edits[chunk_start..index]
            .iter()
            .filter_map(|edit| match edit {
                HistoryLineEdit::Added(text) => Some(text.as_str()),
                HistoryLineEdit::Removed(_) | HistoryLineEdit::Unchanged(_) => None,
            })
            .collect::<Vec<_>>();
        for pair_index in 0..removed.len().max(added.len()) {
            let before_text = removed.get(pair_index).copied();
            let after_text = added.get(pair_index).copied();
            let (kind, before_spans, after_spans) = match (before_text, after_text) {
                (Some(before), Some(after)) => {
                    let (before_spans, after_spans) = modified_history_spans(before, after);
                    (
                        HistoryComparisonLineKind::Modified,
                        Some(before_spans),
                        Some(after_spans),
                    )
                }
                (Some(before), None) => (
                    HistoryComparisonLineKind::Removed,
                    Some(vec![history_span(
                        HistoryComparisonSpanKind::Removed,
                        before,
                    )]),
                    None,
                ),
                (None, Some(after)) => (
                    HistoryComparisonLineKind::Added,
                    None,
                    Some(vec![history_span(HistoryComparisonSpanKind::Added, after)]),
                ),
                (None, None) => unreachable!("comparison chunk must contain a line"),
            };
            let before = before_spans.map(|spans| {
                let line = HistoryComparisonTextLine {
                    line_number: before_line_number,
                    spans,
                };
                before_line_number += 1;
                line
            });
            let after = after_spans.map(|spans| {
                let line = HistoryComparisonTextLine {
                    line_number: after_line_number,
                    spans,
                };
                after_line_number += 1;
                line
            });
            rows.push(HistoryComparisonLine {
                kind,
                before,
                after,
            });
        }
    }
    rows
}

fn comparison_text_line(
    line_number: usize,
    text: &str,
    kind: HistoryComparisonSpanKind,
) -> HistoryComparisonTextLine {
    HistoryComparisonTextLine {
        line_number,
        spans: vec![history_span(kind, text)],
    }
}

fn modified_history_spans(
    before: &str,
    after: &str,
) -> (Vec<HistoryComparisonSpan>, Vec<HistoryComparisonSpan>) {
    let mut before_spans = Vec::new();
    let mut after_spans = Vec::new();
    for edit in history_line_edits(&history_tokens(before), &history_tokens(after)) {
        match edit {
            HistoryLineEdit::Unchanged(text) => {
                append_history_span(
                    &mut before_spans,
                    HistoryComparisonSpanKind::Unchanged,
                    &text,
                );
                append_history_span(
                    &mut after_spans,
                    HistoryComparisonSpanKind::Unchanged,
                    &text,
                );
            }
            HistoryLineEdit::Removed(text) => {
                append_history_span(&mut before_spans, HistoryComparisonSpanKind::Removed, &text)
            }
            HistoryLineEdit::Added(text) => {
                append_history_span(&mut after_spans, HistoryComparisonSpanKind::Added, &text)
            }
        }
    }
    (before_spans, after_spans)
}

fn history_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut previous = None;
    for (index, character) in text.char_indices() {
        let kind = if character.is_alphanumeric() || character == '_' {
            0
        } else if character.is_whitespace() {
            1
        } else {
            3
        };
        if previous.is_some_and(|previous| previous != kind || kind == 2) {
            tokens.push(&text[start..index]);
            start = index;
        }
        previous = Some(kind);
    }
    if start < text.len() {
        tokens.push(&text[start..]);
    }
    tokens
}

fn append_history_span(
    spans: &mut Vec<HistoryComparisonSpan>,
    kind: HistoryComparisonSpanKind,
    text: &str,
) {
    if let Some(last) = spans.last_mut().filter(|span| span.kind == kind) {
        last.text.push_str(text);
    } else {
        spans.push(history_span(kind, text));
    }
}

fn history_span(kind: HistoryComparisonSpanKind, text: &str) -> HistoryComparisonSpan {
    HistoryComparisonSpan {
        kind,
        text: text.to_owned(),
    }
}

/// Where a deleted subtree can be restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreLocation {
    FormerParent(String),
    SectionRoot(String),
}

#[derive(Debug, Clone)]
struct DeletedItem {
    title: String,
    section_id: String,
    kind: HierarchyRowKind,
    former: RestoreLocation,
    former_index: usize,
    location: RestoreLocation,
    deleted_at_unix_millis: u64,
    restoring_checkpoint_id: Option<String>,
    preview_document_id: Option<String>,
    preview_document_title: Option<String>,
    preview: Option<DeletedDocumentPreview>,
}

#[derive(Debug, Clone)]
struct DeletedDocumentPreview {
    document_id: String,
    title: String,
    semantic: SemanticDocument,
}

/// One Recently Deleted item in deterministic tombstone-ID order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentlyDeletedItem<'a> {
    pub node_id: &'a str,
    pub title: &'a str,
    pub section_id: &'a str,
    pub kind: HierarchyRowKind,
    pub former_location: &'a RestoreLocation,
    pub former_index: usize,
    pub restore_location: &'a RestoreLocation,
    pub deleted_at_unix_millis: u64,
    pub restoring_checkpoint_id: Option<&'a str>,
    pub preview_document_id: Option<&'a str>,
    pub formatted_preview_available: bool,
}

/// Canonical, read-only content for the selected Recently Deleted item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentlyDeletedPreview<'a> {
    pub document_id: &'a str,
    pub title: &'a str,
    pub semantic: &'a SemanticDocument,
}

/// Recently Deleted list/detail presentation state.
#[derive(Debug, Clone)]
pub struct RecentlyDeletedState {
    items: BTreeMap<String, DeletedItem>,
    default_root: String,
    selected_item_id: Option<String>,
}

impl RecentlyDeletedState {
    fn fixture() -> Self {
        Self {
            items: BTreeMap::from([(
                "deleted-part".to_owned(),
                DeletedItem {
                    title: "Deleted Part".to_owned(),
                    section_id: "manuscript".to_owned(),
                    kind: HierarchyRowKind::Group,
                    former: RestoreLocation::FormerParent("part-one".to_owned()),
                    former_index: 0,
                    location: RestoreLocation::FormerParent("part-one".to_owned()),
                    deleted_at_unix_millis: 0,
                    restoring_checkpoint_id: None,
                    preview_document_id: Some("deleted-part".to_owned()),
                    preview_document_title: Some("Deleted Part".to_owned()),
                    preview: Some(DeletedDocumentPreview {
                        document_id: "deleted-part".to_owned(),
                        title: "Deleted Part".to_owned(),
                        semantic: SemanticDocument::default(),
                    }),
                },
            )]),
            default_root: "manuscript".to_owned(),
            selected_item_id: Some("deleted-part".to_owned()),
        }
    }

    fn from_snapshot(snapshot: &ProjectSnapshot) -> Self {
        let project = &snapshot.project;
        let documents = snapshot
            .documents
            .iter()
            .map(|document| (document.document_id, document))
            .collect::<BTreeMap<_, _>>();
        let mut items = BTreeMap::new();
        for (node_id, tombstone) in &project.deleted {
            if tombstone.section == ProjectSection::Unfiled {
                continue;
            }
            let id = stable_id_string(node_id.as_bytes());
            let former_parent = stable_id_string(tombstone.former_parent.as_bytes());
            let section_id = stable_id_string(tombstone.section.root_id().as_bytes());
            let former = RestoreLocation::FormerParent(former_parent.clone());
            let former_is_live_container = project
                .nodes
                .get(tombstone.former_parent)
                .is_some_and(|node| node.kind.can_have_children());
            let location = if former_is_live_container {
                former.clone()
            } else {
                RestoreLocation::SectionRoot(section_id.clone())
            };
            let preview_candidate = tombstone.subtree.iter().find_map(|deleted| {
                let NodeKind::Document(document_id) = deleted.node.kind else {
                    return None;
                };
                Some((document_id, deleted.node.title.clone()))
            });
            let preview = preview_candidate.as_ref().and_then(|(document_id, title)| {
                let document = documents.get(document_id)?;
                let semantic = EditorCoreSession::open(CanonicalDocumentLoad::new(
                    document.document_id,
                    document.body.clone(),
                ))
                .ok()?
                .canonical_projection()
                .semantic()
                .clone();
                Some(DeletedDocumentPreview {
                    document_id: stable_id_string(document_id.as_bytes()),
                    title: title.clone(),
                    semantic,
                })
            });
            let preview_document_id = preview_candidate
                .as_ref()
                .map(|(document, _)| stable_id_string(document.as_bytes()));
            let preview_document_title = preview_candidate.map(|(_, title)| title);
            items.insert(
                id,
                DeletedItem {
                    title: tombstone.title.clone(),
                    section_id,
                    kind: match tombstone.kind {
                        NodeKind::Root(_) => HierarchyRowKind::Root,
                        NodeKind::Group => HierarchyRowKind::Group,
                        NodeKind::Document(_) => HierarchyRowKind::Document,
                    },
                    former,
                    former_index: tombstone.former_index,
                    location,
                    deleted_at_unix_millis: tombstone.deleted_at_unix_millis,
                    restoring_checkpoint_id: tombstone
                        .restoring_checkpoint
                        .map(|id| stable_id_string(id.as_bytes())),
                    preview_document_id,
                    preview_document_title,
                    preview,
                },
            );
        }
        let selected_item_id = selected_item_id(&items);
        Self {
            items,
            default_root: stable_id_string(ProjectSection::Manuscript.root_id().as_bytes()),
            selected_item_id,
        }
    }

    fn reconcile_snapshot(&mut self, snapshot: &ProjectSnapshot) {
        let mut authoritative = Self::from_snapshot(snapshot);
        for (id, item) in &mut authoritative.items {
            if item.preview.is_none()
                && let Some(previous) = self.items.get_mut(id)
                && item.restoring_checkpoint_id.is_some()
                && item.restoring_checkpoint_id == previous.restoring_checkpoint_id
                && item.preview_document_id == previous.preview_document_id
                && item.deleted_at_unix_millis == previous.deleted_at_unix_millis
            {
                // Checkpoint content is immutable; unrelated saves must not blank it.
                item.preview = previous.preview.take();
                if let Some(preview) = item.preview.as_mut()
                    && let Some(title) = &item.preview_document_title
                {
                    preview.title.clone_from(title);
                }
            }
        }
        if self
            .selected_item_id
            .as_ref()
            .is_some_and(|id| authoritative.items.contains_key(id))
        {
            authoritative.selected_item_id = self.selected_item_id.clone();
        }
        *self = authoritative;
    }

    pub fn has_formatted_preview(&self) -> bool {
        self.items.values().any(|item| item.preview.is_some())
    }

    pub fn restore_location(&self, node_id: &str) -> RestoreLocation {
        self.items
            .get(node_id)
            .map(|item| item.location.clone())
            .unwrap_or_else(|| RestoreLocation::SectionRoot(self.default_root.clone()))
    }

    pub fn items(&self) -> Vec<RecentlyDeletedItem<'_>> {
        let mut items = self
            .items
            .iter()
            .map(|(id, item)| RecentlyDeletedItem {
                node_id: id,
                title: &item.title,
                section_id: &item.section_id,
                kind: item.kind,
                former_location: &item.former,
                former_index: item.former_index,
                restore_location: &item.location,
                deleted_at_unix_millis: item.deleted_at_unix_millis,
                restoring_checkpoint_id: item.restoring_checkpoint_id.as_deref(),
                preview_document_id: item.preview_document_id.as_deref(),
                formatted_preview_available: item.preview.is_some(),
            })
            .collect::<Vec<_>>();
        items.sort_by(|left, right| {
            right
                .deleted_at_unix_millis
                .cmp(&left.deleted_at_unix_millis)
                .then_with(|| left.node_id.cmp(right.node_id))
        });
        items
    }

    pub fn formatted_preview_available(&self, node_id: &str) -> bool {
        self.items
            .get(node_id)
            .is_some_and(|item| item.preview.is_some())
    }

    pub fn selected_item_id(&self) -> Option<&str> {
        self.selected_item_id.as_deref()
    }

    pub fn selected_preview(&self) -> Option<RecentlyDeletedPreview<'_>> {
        let item = self.items.get(self.selected_item_id.as_deref()?)?;
        let preview = item.preview.as_ref()?;
        Some(RecentlyDeletedPreview {
            document_id: &preview.document_id,
            title: &preview.title,
            semantic: &preview.semantic,
        })
    }

    pub const fn has_purge_action(&self) -> bool {
        false
    }

    fn select(&mut self, node_id: String) {
        if self.items.contains_key(&node_id) {
            self.selected_item_id = Some(node_id);
        }
    }

    fn set_preview(
        &mut self,
        node_id: &str,
        document_id: &str,
        semantic: SemanticDocument,
    ) -> bool {
        let Some(item) = self.items.get_mut(node_id) else {
            return false;
        };
        if item.preview_document_id.as_deref() != Some(document_id) {
            return false;
        }
        let Some(title) = item.preview_document_title.clone() else {
            return false;
        };
        item.preview = Some(DeletedDocumentPreview {
            document_id: document_id.to_owned(),
            title,
            semantic,
        });
        true
    }
}

fn selected_item_id(items: &BTreeMap<String, DeletedItem>) -> Option<String> {
    items
        .iter()
        .max_by(|(left_id, left), (right_id, right)| {
            left.deleted_at_unix_millis
                .cmp(&right.deleted_at_unix_millis)
                .then_with(|| right_id.cmp(left_id))
        })
        .map(|(id, _)| id.clone())
}

/// Export progress and terminal presentation states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportState {
    Ready,
    ChoosingDestination,
    Planning,
    Exporting { completed: u64, total: u64 },
    Committing,
    Cancelling,
    Succeeded { artifact: ExportArtifact },
    Cancelled,
    Failed(String),
}

/// Fixed whole-manuscript export controls and feedback.
#[derive(Debug, Clone)]
pub struct ExportViewState {
    state: ExportState,
    // Cancelling the platform picker must not discard a completed artifact or error.
    state_before_destination_choice: Option<ExportState>,
    numbering_documents: bool,
    project_settings: ProjectExportSettings,
    node_settings: BTreeMap<String, ProjectExportSettings>,
    destination: Option<String>,
}

impl Default for ExportViewState {
    fn default() -> Self {
        Self {
            state: ExportState::Ready,
            state_before_destination_choice: None,
            numbering_documents: false,
            project_settings: ProjectExportSettings::default(),
            node_settings: BTreeMap::new(),
            destination: None,
        }
    }
}

impl ExportViewState {
    pub const fn is_entire_manuscript_only(&self) -> bool {
        true
    }

    pub const fn has_partial_inclusion_controls(&self) -> bool {
        false
    }

    pub fn state(&self) -> ExportState {
        self.state.clone()
    }

    pub fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }

    pub const fn numbers_documents(&self) -> bool {
        self.numbering_documents
    }

    pub const fn can_open_result(&self) -> bool {
        matches!(self.state, ExportState::Succeeded { .. })
    }

    pub const fn can_cancel(&self) -> bool {
        matches!(
            self.state,
            ExportState::Planning | ExportState::Exporting { .. } | ExportState::Committing
        )
    }

    pub const fn can_start(&self) -> bool {
        self.destination.is_some() && self.can_configure()
    }

    pub const fn can_configure(&self) -> bool {
        matches!(
            self.state,
            ExportState::Ready
                | ExportState::Succeeded { .. }
                | ExportState::Cancelled
                | ExportState::Failed(_)
        )
    }

    pub const fn can_reveal_result(&self) -> bool {
        self.can_open_result()
    }

    pub const fn project_settings(&self) -> ProjectExportSettings {
        self.project_settings
    }

    pub fn node_settings(&self, node_id: &str) -> Option<ProjectExportSettings> {
        self.node_settings.get(node_id).copied()
    }

    fn reconcile_project(&mut self, project: &Project) {
        self.project_settings = project.export_settings;
        self.node_settings = project
            .nodes
            .iter()
            .map(|(id, node)| (stable_id_string(id.as_bytes()), node.export_settings))
            .collect();
    }
}

/// Save frontier shown in the project status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveState {
    SavedThrough(u64),
    Dirty { current_revision: u64 },
    Saving { through_revision: u64 },
    Error(String),
}

/// Nonblocking save, recovery, and close presentation state.
#[derive(Debug, Clone)]
pub struct SaveViewState {
    state: SaveState,
    recovery_intact: bool,
    close_waiting: bool,
}

impl SaveViewState {
    fn fixture() -> Self {
        Self {
            state: SaveState::SavedThrough(1),
            recovery_intact: true,
            close_waiting: false,
        }
    }

    pub fn state(&self) -> SaveState {
        self.state.clone()
    }

    pub const fn editing_remains_available(&self) -> bool {
        true
    }

    pub const fn recovery_remains_intact(&self) -> bool {
        self.recovery_intact
    }

    pub const fn claims_saved(&self) -> bool {
        matches!(self.state, SaveState::SavedThrough(_))
    }

    pub const fn close_is_waiting_for_retry_or_cancel(&self) -> bool {
        self.close_waiting
    }
}

/// Full-area content states that retain their surrounding workspace context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentState {
    Ready,
    Empty,
    Loading,
    Error(String),
    Recovery,
}

impl ContentState {
    pub const fn uses_full_available_content_area(&self) -> bool {
        true
    }
}

/// Recovery-choice presentation state.
#[derive(Debug, Clone)]
pub struct RecoveryState {
    accepted: bool,
    durable_save_completed: bool,
    accepted_records: usize,
    affected_documents: Vec<(String, u64)>,
    isolation: Option<String>,
    error: Option<String>,
    resolving: bool,
    details_expanded: bool,
}

/// One document affected by recovery. Recovery reconciliation reports a
/// document revision, but it does not report recovered word counts or edit
/// timestamps, so those values remain unavailable instead of being inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryDocumentSummary<'a> {
    pub document_id: &'a str,
    pub display_title: Option<&'a str>,
    pub recovered_word_count: Option<usize>,
    pub last_edit: Option<&'a str>,
    pub revision: u64,
}

/// Whether recovery can honestly confirm the History note shown by a surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryHistoryPreservation {
    Unavailable,
}

impl RecoveryState {
    pub fn details_expanded(&self) -> bool {
        self.details_expanded
    }

    pub const fn is_disposable_after_durable_save(&self) -> bool {
        self.accepted && self.durable_save_completed
    }

    pub const fn durable_save_completed(&self) -> bool {
        self.durable_save_completed
    }

    pub const fn accepted_records(&self) -> usize {
        self.accepted_records
    }

    pub fn affected_documents(&self) -> &[(String, u64)] {
        &self.affected_documents
    }

    pub fn isolation(&self) -> Option<&str> {
        self.isolation.as_deref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub const fn is_resolving(&self) -> bool {
        self.resolving
    }

    pub const fn history_preservation(&self) -> RecoveryHistoryPreservation {
        RecoveryHistoryPreservation::Unavailable
    }
}

/// Project operations that can complete asynchronously.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProjectTask {
    GlobalSearch {
        generation: u64,
    },
    ReplacementPreview,
    ApplyReplacement,
    LoadHistory,
    PreviewHistory {
        checkpoint_id: String,
    },
    PreviewDeleted {
        node_id: String,
        checkpoint_id: String,
        document_id: String,
    },
    RestoreHistory {
        checkpoint_id: String,
    },
    RestoreDeleted {
        node_id: String,
    },
    Save {
        through_revision: u64,
    },
    Export {
        source_revision: u64,
    },
    ReconcileRecovery,
    AcceptRecovery,
    DiscardRecovery,
    PersistWorkspace,
}

fn project_task_name(task: &ProjectTask) -> &'static str {
    match task {
        ProjectTask::GlobalSearch { .. } => "search",
        ProjectTask::ReplacementPreview | ProjectTask::ApplyReplacement => "replacement",
        ProjectTask::LoadHistory
        | ProjectTask::PreviewHistory { .. }
        | ProjectTask::RestoreHistory { .. } => "history",
        ProjectTask::PreviewDeleted { .. } | ProjectTask::RestoreDeleted { .. } => {
            "recently-deleted"
        }
        ProjectTask::Save { .. } => "save",
        ProjectTask::Export { .. } => "export",
        ProjectTask::ReconcileRecovery
        | ProjectTask::AcceptRecovery
        | ProjectTask::DiscardRecovery => "recovery",
        ProjectTask::PersistWorkspace => "workspace",
    }
}

fn project_error_title(operation: &str) -> &'static str {
    match operation {
        "save" => "Couldn't save changes",
        "export" => "Couldn't export your project",
        "history" => "Couldn't complete the History request",
        "recovery" => "Couldn't recover unsaved changes",
        "search" => "Couldn't search this project",
        "replacement" => "Couldn't replace project text",
        "recently-deleted" => "Couldn't restore that item",
        "editor" => "Couldn't update the editor",
        _ => "Couldn't complete that action",
    }
}

fn project_error_detail(operation: &str) -> &'static str {
    match operation {
        "save" => "Your changes are still open. Try saving again.",
        "recovery" => {
            "Please try again. ParchMint has kept the project open so you can choose how to proceed."
        }
        _ => "Please try again. ParchMint wrote technical details to its local debug log.",
    }
}

/// Exact identity for delayed work in one live project session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTaskTicket {
    session: u64,
    task: ProjectTask,
    request: u64,
    captured_project_revision: u64,
}

impl ProjectTaskTicket {
    pub const fn session(&self) -> u64 {
        self.session
    }

    pub fn task(&self) -> &ProjectTask {
        &self.task
    }

    pub const fn request(&self) -> u64 {
        self.request
    }

    pub const fn captured_project_revision(&self) -> u64 {
        self.captured_project_revision
    }
}

/// Typed delayed payloads accepted only for their matching task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectTaskPayload {
    SearchBatch {
        results: Vec<GlobalSearchResult>,
        finished: bool,
    },
    ReplacementPreviewReady,
    ReplacementApplied {
        revision: u64,
    },
    HistoryLoaded {
        checkpoints: Vec<HistoryCheckpointRow>,
    },
    HistoryPreviewReady {
        preview: Box<HistoryPreviewData>,
        current_document: Option<HistoryCurrentDocument>,
        comparison: Option<HistoryComparison>,
    },
    DeletedPreviewReady {
        node_id: String,
        checkpoint_id: String,
        document_id: String,
        semantic: SemanticDocument,
    },
    HistoryRestored {
        revision: u64,
    },
    DeletedRestored {
        revision: u64,
    },
    SavedThrough(u64),
    ExportProgress {
        completed: u64,
        total: u64,
    },
    ExportSucceeded {
        artifact: ExportArtifact,
    },
    ExportPlanning,
    ExportCommitting,
    ExportCancelled,
    RecoveryAccepted {
        revision: u64,
    },
    RecoveryCanceled,
    RecoveryUnavailable,
    RecoveryAvailable {
        accepted_records: usize,
        affected_documents: Vec<(String, u64)>,
        isolation: Option<String>,
    },
    RecoveryDiscarded {
        revision: u64,
    },
    WorkspacePersisted,
    Failed(String),
}

/// A delayed project completion carrying its full request identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTaskCompletion {
    ticket: ProjectTaskTicket,
    payload: ProjectTaskPayload,
}

impl ProjectTaskCompletion {
    pub fn for_ticket(ticket: ProjectTaskTicket, payload: ProjectTaskPayload) -> Self {
        Self { ticket, payload }
    }

    pub fn ticket(&self) -> &ProjectTaskTicket {
        &self.ticket
    }

    pub fn payload(&self) -> &ProjectTaskPayload {
        &self.payload
    }
}

/// The assistant and the existing annotation surface share one dock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssistantDockTab {
    #[default]
    Ask,
    Check,
    Research,
    Notes,
}

impl AssistantDockTab {
    pub(crate) fn request_mode(self) -> parchmint_assistant_api::AssistantMode {
        match self {
            Self::Check => parchmint_assistant_api::AssistantMode::Check,
            Self::Research => parchmint_assistant_api::AssistantMode::Research,
            _ => parchmint_assistant_api::AssistantMode::Ask,
        }
    }
    pub(crate) fn from_mode(mode: parchmint_assistant_api::AssistantMode) -> Self {
        match mode {
            parchmint_assistant_api::AssistantMode::Ask => Self::Ask,
            parchmint_assistant_api::AssistantMode::Check => Self::Check,
            parchmint_assistant_api::AssistantMode::Research => Self::Research,
        }
    }
}

pub(crate) const DEFAULT_CHECK_PROMPT: &str = "Check this material for continuity.";

#[derive(Debug, Clone)]
pub(crate) struct AssistantTurn {
    pub(crate) mode: AssistantDockTab,
    pub(crate) question: String,
    pub(crate) result: parchmint_ui_api::AssistantWorkflowResult,
}

#[derive(Debug, Clone)]
pub(crate) struct AssistantSelectionAttachment {
    pub(crate) selected: parchmint_ui_api::AssistantSelectedText,
    pub(crate) session: parchmint_editor_api::SharedEditorSession,
    pub(crate) range: parchmint_editor_api::EditorSelection,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AssistantThread {
    /// Mode of the next request, independent of conversation identity.
    pub(crate) mode: AssistantDockTab,
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) auto_title: bool,
    pub(crate) menu_open: bool,
    pub(crate) list_open: bool,
    pub(crate) conversation_search: String,
    pub(crate) conversation_menu: Option<String>,
    pub(crate) conversation_menu_point: Option<iced::Point>,
    pub(crate) selection_attachment: Option<AssistantSelectionAttachment>,
    pub(crate) renaming: bool,
    pub(crate) rename_draft: String,
    pub(crate) confirming_delete: bool,
    pub(crate) draft: String,
    pub(crate) draft_editor: text_editor::Content,
    draft_undo: Vec<AssistantDraftRevision>,
    draft_redo: Vec<AssistantDraftRevision>,
    pub(crate) prompt_history: Vec<String>,
    prompt_browse: Option<(usize, AssistantDraftRevision)>,
    pub(crate) turns: Vec<AssistantTurn>,
    /// Session-local presentation window; zero from Default means the first page.
    pub(crate) presentation_turn_limit: usize,
    pub(crate) history_away_from_latest: bool,
    pub(crate) history_scroll_request: u64,
    pub(crate) pending: Option<AssistantPending>,
    /// Transient output for this request, never part of saved conversations.
    pub(crate) progress: std::sync::Arc<std::sync::Mutex<String>>,
    pub(crate) error: Option<String>,
    pub(crate) next_request: u64,
    pub(crate) note_proposal: Option<String>,
    pub(crate) edit_proposal: Option<AssistantEditProposal>,
    pub(crate) interrupted_prompts: Vec<String>,
    pub(crate) interrupted_modes: Vec<AssistantDockTab>,
    pub(crate) confirming_clear: bool,
    pub(crate) expanded_context: BTreeSet<usize>,
    pub(crate) expanded_findings: BTreeSet<(usize, usize)>,
    pub(crate) context_controls_open: bool,
    pub(crate) pinned_context: BTreeSet<String>,
    pub(crate) excluded_context: BTreeSet<String>,
    pub(crate) context_scope: Option<String>,
    pub(crate) selection_only: bool,
    pub(crate) reference_selected: usize,
    pub(crate) reference_dismissed: bool,
    pub(crate) reference_menu: Option<(String, iced::Point)>,
    /// One-request consent; never persisted or inherited by a new conversation.
    pub(crate) explicit_notes: Option<parchmint_ui_api::AssistantExplicitNotes>,
    pub(crate) research_import: Option<ResearchImportDraft>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantNotesChoice {
    ByRequest,
    CurrentDocument,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantContextRule {
    Pinned,
    Excluded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResearchImportForm {
    Summary,
    SourceLink,
    Original,
}

fn research_import_nonce() -> [u8; 16] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_IMPORT: AtomicU64 = AtomicU64::new(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut seed = Vec::with_capacity(28);
    seed.extend_from_slice(&now.to_be_bytes());
    seed.extend_from_slice(&std::process::id().to_be_bytes());
    seed.extend_from_slice(&NEXT_IMPORT.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    let hash = parchmint_project_format::ContentHash::of_bytes(&seed);
    let mut nonce = [0; 16];
    nonce.copy_from_slice(&hash.as_bytes()[..16]);
    nonce
}

impl AssistantThread {
    pub(crate) fn follow_latest(&mut self) {
        self.history_away_from_latest = false;
        self.history_scroll_request = self.history_scroll_request.saturating_add(1);
    }

    pub(crate) fn append_turn(&mut self, turn: AssistantTurn) {
        if self.history_away_from_latest {
            // Keep the first mounted reply while the author reads older context.
            self.presentation_turn_limit = self.presentation_turn_limit.max(20).saturating_add(1);
        }
        self.turns.push(turn);
    }

    pub(crate) fn visible_turn_start(&self) -> usize {
        self.turns
            .len()
            .saturating_sub(self.presentation_turn_limit.max(20))
    }

    /// Record accepted requests, including requests subsequently cancelled or failed.
    pub(crate) fn record_prompt(&mut self, prompt: &str) {
        if prompt.trim().is_empty() || prompt.len() > ASSISTANT_DRAFT_HISTORY_BYTES {
            return;
        }
        if self.prompt_history.last().is_none_or(|last| last != prompt) {
            self.prompt_history.push(prompt.to_owned());
        }
        while self.prompt_history.len() > 64
            || self.prompt_history.iter().map(String::len).sum::<usize>()
                > ASSISTANT_DRAFT_HISTORY_BYTES
        {
            self.prompt_history.remove(0);
        }
        self.prompt_browse = None;
    }

    /// Absolute document boundaries deliberately leave wrapped/multiline navigation alone.
    pub(crate) fn can_browse_prompt(&self, direction: i32) -> bool {
        let cursor = self.draft_editor.cursor();
        if cursor.selection.is_some() || self.prompt_history.is_empty() {
            return false;
        }
        if direction < 0 {
            cursor.position.line == 0 && cursor.position.column == 0
        } else {
            self.prompt_browse.is_some()
                && cursor.position.line == self.draft.split('\n').count() - 1
                && cursor.position.column
                    == self.draft.rsplit('\n').next().unwrap_or_default().len()
        }
    }

    fn browse_prompt(&mut self, direction: i32) {
        if !self.can_browse_prompt(direction) {
            return;
        }
        let (index, scratch) = self.prompt_browse.take().unwrap_or_else(|| {
            (
                self.prompt_history.len(),
                AssistantDraftRevision {
                    text: self.draft.clone(),
                    cursor: self.draft_editor.cursor(),
                },
            )
        });
        let next = if direction < 0 {
            index.saturating_sub(1)
        } else {
            index + 1
        };
        let (value, cursor) = if next >= self.prompt_history.len() {
            (scratch.text, scratch.cursor)
        } else {
            let value = self.prompt_history[next].clone();
            let line = if direction < 0 {
                0
            } else {
                value.split('\n').count() - 1
            };
            let column = if direction < 0 {
                0
            } else {
                value.rsplit('\n').next().unwrap_or_default().len()
            };
            self.prompt_browse = Some((next, scratch));
            (
                value,
                text_editor::Cursor {
                    position: text_editor::Position { line, column },
                    selection: None,
                },
            )
        };
        remember_assistant_draft(
            &mut self.draft_undo,
            &self.draft,
            self.draft_editor.cursor(),
        );
        self.draft_redo.clear();
        self.draft = value;
        self.draft_editor = text_editor::Content::with_text(&self.draft);
        self.draft_editor.move_to(cursor);
        self.explicit_notes = None;
        self.reference_selected = 0;
        self.reference_dismissed = true;
    }

    fn new() -> Self {
        Self {
            id: stable_id_string(&research_import_nonce()),
            title: "New conversation".to_owned(),
            auto_title: true,
            presentation_turn_limit: 20,
            ..Self::default()
        }
    }

    pub(crate) fn remember_interrupted(&mut self, prompt: String, mode: AssistantDockTab) {
        if !self.interrupted_prompts.iter().enumerate().any(|(i, old)| {
            old == &prompt && self.interrupted_modes.get(i).copied().unwrap_or(self.mode) == mode
        }) {
            self.interrupted_prompts.push(prompt);
            self.interrupted_modes.push(mode);
        }
    }

    pub(crate) fn forget_interrupted(&mut self, prompt: &str, mode: AssistantDockTab) {
        for index in (0..self.interrupted_prompts.len()).rev() {
            if self.interrupted_prompts[index] == prompt
                && self
                    .interrupted_modes
                    .get(index)
                    .copied()
                    .unwrap_or(self.mode)
                    == mode
            {
                self.interrupted_prompts.remove(index);
                if index < self.interrupted_modes.len() {
                    self.interrupted_modes.remove(index);
                }
            }
        }
    }

    pub(crate) fn clear_draft(&mut self) {
        self.prompt_browse = None;
        self.draft.clear();
        self.draft_editor = text_editor::Content::new();
        self.draft_undo.clear();
        self.draft_redo.clear();
    }
}

const ASSISTANT_DRAFT_HISTORY_BYTES: usize = 1024 * 1024;
const ASSISTANT_DRAFT_HISTORY_ERROR: &str = "This draft is too large to undo safely.";

#[derive(Debug, Clone)]
struct AssistantDraftRevision {
    text: String,
    cursor: text_editor::Cursor,
}

fn remember_assistant_draft(
    history: &mut Vec<AssistantDraftRevision>,
    value: &str,
    cursor: text_editor::Cursor,
) {
    const MAX_HISTORY_ENTRIES: usize = 64;
    if value.len() > ASSISTANT_DRAFT_HISTORY_BYTES {
        history.clear();
        return;
    }
    history.push(AssistantDraftRevision {
        text: value.to_owned(),
        cursor,
    });
    while history.len() > MAX_HISTORY_ENTRIES
        || history.iter().map(|entry| entry.text.len()).sum::<usize>()
            > ASSISTANT_DRAFT_HISTORY_BYTES
    {
        history.remove(0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssistantConversationChoice {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) preview: String,
    pub(crate) pending: bool,
}

/// Local topic labels avoid sending an extra request just to name a conversation.
pub(crate) fn assistant_topic_title(
    prompt: &str,
    answer: &str,
    context_title: Option<&str>,
) -> String {
    let heading = answer
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| {
            let line = line.trim();
            line.starts_with('#')
                .then(|| line.trim_start_matches('#').trim().trim_matches('*').trim())
        })
        .filter(|heading| {
            !heading.is_empty()
                && !matches!(
                    heading.to_ascii_lowercase().as_str(),
                    "answer" | "summary" | "research" | "response" | "overview"
                )
        });
    let mut topic = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    for _ in 0..5 {
        let lower = topic.to_ascii_lowercase();
        let prefix = [
            "please ",
            "can you ",
            "could you ",
            "would you ",
            "will you ",
            "help me ",
            "i'd like you to ",
            "i want you to ",
            "tell me about ",
            "give me a summary of ",
            "summarize ",
            "explain ",
        ]
        .into_iter()
        .find(|prefix| lower.starts_with(prefix));
        if let Some(prefix) = prefix {
            topic = topic[prefix.len()..].trim().to_owned();
        } else {
            break;
        }
    }
    topic = topic
        .trim_matches(|character: char| {
            character.is_whitespace() || matches!(character, '?' | '!' | '.' | ':' | '#')
        })
        .to_owned();
    let words = topic
        .to_ascii_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let generic = !words.is_empty()
        && words.len() <= 6
        && words.iter().all(|word| {
            [
                "this",
                "here",
                "document",
                "notes",
                "selection",
                "it",
                "my",
                "what",
                "happens",
                "about",
                "tell",
                "me",
                "the",
                "selected",
            ]
            .contains(&word.as_str())
                || word.starts_with('@')
        });
    let candidate = heading.map(str::to_owned).unwrap_or_else(|| {
        if generic && let Some(title) = context_title.filter(|title| !title.trim().is_empty()) {
            return title.to_owned();
        }
        topic
    });
    let mut title = String::new();
    for word in candidate.split_whitespace().take(7) {
        let separator = usize::from(!title.is_empty());
        if title.chars().count() + separator + word.chars().count() > 48 {
            break;
        }
        if separator != 0 {
            title.push(' ');
        }
        title.push_str(word);
    }
    if title.is_empty() {
        title = candidate.chars().take(48).collect();
    }
    if title.trim().is_empty() {
        return "New conversation".into();
    }
    let mut characters = title.chars();
    let initial = characters
        .next()
        .unwrap()
        .to_uppercase()
        .collect::<String>();
    format!("{initial}{}", characters.as_str())
}

/// Ephemeral origin for a citation jump; never saved with conversations.
#[derive(Debug, Clone)]
pub(crate) enum AssistantReturnLocation {
    Scratch {
        tab_id: String,
    },
    Document {
        tab_id: String,
        document: parchmint_domain::DocumentId,
        session: parchmint_editor_api::SharedEditorSession,
        revision: parchmint_editor_api::EditorRevision,
        selection: parchmint_editor_api::EditorSelection,
        scroll_y: f32,
    },
}

impl AssistantReturnLocation {
    pub(crate) fn tab_id(&self) -> &str {
        match self {
            Self::Scratch { tab_id } | Self::Document { tab_id, .. } => tab_id,
        }
    }
}

impl std::fmt::Display for AssistantConversationChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResearchDestination {
    pub(crate) id: String,
    pub(crate) label: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ResearchOriginalView {
    pub(crate) source_id: parchmint_domain::ResearchSourceId,
    pub(crate) filename: String,
    pub(crate) sha256: [u8; 32],
}
impl std::fmt::Display for ResearchDestination {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResearchImportDraft {
    pub(crate) nonce: [u8; 16],
    pub(crate) title: String,
    pub(crate) parent_id: String,
    pub(crate) question: String,
    pub(crate) answer: String,
    pub(crate) answer_editor: text_editor::Content,
    pub(crate) sources: Vec<parchmint_assistant_api::WebCitation>,
    pub(crate) form: ResearchImportForm,
    pub(crate) retrieved_at: u64,
    pub(crate) manual_url: Option<String>,
    pub(crate) original_source: usize,
    pub(crate) pending: bool,
    pub(crate) uncertain: bool,
    pub(crate) error: Option<String>,
    pub(crate) fresh_id_on_edit: bool,
}

impl ResearchImportDraft {
    fn start_new_identity_if_edited(&mut self, changed: bool) {
        if changed && self.fresh_id_on_edit {
            self.nonce = research_import_nonce();
            self.fresh_id_on_edit = false;
        }
    }
}

fn save_research_import(
    draft: &ResearchImportDraft,
) -> parchmint_ui_api::AssistantSavedResearchImport {
    parchmint_ui_api::AssistantSavedResearchImport {
        nonce: draft.nonce,
        title: draft.title.clone(),
        parent_id: draft.parent_id.clone(),
        question: draft.question.clone(),
        answer: draft.answer.clone(),
        sources: draft.sources.clone(),
        form: match draft.form {
            ResearchImportForm::Summary => parchmint_ui_api::AssistantSavedResearchForm::Summary,
            ResearchImportForm::SourceLink => {
                parchmint_ui_api::AssistantSavedResearchForm::SourceLink
            }
            ResearchImportForm::Original => parchmint_ui_api::AssistantSavedResearchForm::Original,
        },
        retrieved_at: draft.retrieved_at,
        manual_url: draft.manual_url.clone(),
        original_source: draft.original_source,
        fresh_id_on_edit: draft.fresh_id_on_edit,
        commit_started: draft.pending || draft.uncertain,
    }
}

fn restore_research_import(
    draft: parchmint_ui_api::AssistantSavedResearchImport,
) -> ResearchImportDraft {
    ResearchImportDraft {
        nonce: draft.nonce,
        title: draft.title,
        parent_id: draft.parent_id,
        question: draft.question,
        answer_editor: text_editor::Content::with_text(&draft.answer),
        answer: draft.answer,
        sources: draft.sources,
        form: match draft.form {
            parchmint_ui_api::AssistantSavedResearchForm::Summary => ResearchImportForm::Summary,
            parchmint_ui_api::AssistantSavedResearchForm::SourceLink => {
                ResearchImportForm::SourceLink
            }
            parchmint_ui_api::AssistantSavedResearchForm::Original => ResearchImportForm::Original,
        },
        retrieved_at: draft.retrieved_at,
        manual_url: draft.manual_url,
        original_source: draft.original_source,
        fresh_id_on_edit: draft.fresh_id_on_edit,
        pending: false,
        uncertain: draft.commit_started,
        error: None,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AssistantNoteOrigin {
    pub(crate) document: parchmint_domain::DocumentId,
    pub(crate) session: parchmint_editor_api::SharedEditorSession,
    pub(crate) view: parchmint_editor_api::ViewId,
    pub(crate) revision: parchmint_editor_api::EditorRevision,
    pub(crate) selection: parchmint_editor_api::EditorSelection,
}

#[derive(Debug, Clone)]
pub(crate) struct AssistantPending {
    pub(crate) mode: AssistantDockTab,
    pub(crate) id: u64,
    pub(crate) prompt: String,
    pub(crate) cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) note_origin: Option<AssistantNoteOrigin>,
    pub(crate) edit_origin: Option<AssistantEditOrigin>,
}

#[derive(Debug, Clone)]
pub(crate) struct AssistantEditOrigin {
    pub(crate) turn: usize,
    pub(crate) finding: usize,
    pub(crate) evidence: usize,
    pub(crate) scope: parchmint_assistant_api::CheckScope,
    pub(crate) finding_snapshot: parchmint_assistant_api::CheckFinding,
    pub(crate) session: Option<parchmint_editor_api::SharedEditorSession>,
}

#[derive(Debug, Clone)]
pub(crate) struct AssistantEditProposal {
    pub(crate) origin: AssistantEditOrigin,
    pub(crate) target: parchmint_ui_api::AssistantEditProposalTarget,
    pub(crate) replacement: String,
    pub(crate) usage_warning: Option<String>,
}

/// An in-memory password input that is redacted from message diagnostics.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AssistantSecretDraft(String);

impl AssistantSecretDraft {
    pub fn new(value: String) -> Self {
        Self(value)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AssistantSecretDraft {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone)]
pub struct AssistantSettingsState {
    pub(crate) plan_requests_blocked: bool,
    pub(crate) pending_plan_account: Option<String>,
    pub(crate) plan_welcome: bool,
    pub(crate) plan_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) confirm_chatgpt: bool,
    pub(crate) profile: parchmint_preferences::AssistantPreferences,
    pub(crate) saved_profile: parchmint_preferences::AssistantPreferences,
    pub(crate) key: AssistantSecretDraft,
    pub(crate) session_only: bool,
    pub(crate) dirty: bool,
    pub(crate) busy: bool,
    pub(crate) error: Option<String>,
    pub(crate) edit_generation: u64,
    pub(crate) show_budget: bool,
    pub(crate) show_system_prompt: bool,
    pub(crate) system_prompt_mode: parchmint_assistant_api::AssistantMode,
    pub(crate) system_prompt_editor: Option<AssistantSystemPromptEditor>,
    pub(crate) budget_draft: String,
    pub(crate) warning_draft: String,
    pub(crate) reset_draft: String,
    pub(crate) models: Vec<String>,
    pub(crate) models_profile: Option<parchmint_preferences::AssistantPreferences>,
    pub(crate) models_loading: bool,
    pub(crate) models_error: Option<String>,
    pub(crate) model_filter: String,
    model_catalogs: Vec<AssistantModelCatalog>,
    model_catalog_request: Option<(u64, AssistantModelCatalogIdentity)>,
    model_catalog_generation: u64,
    model_catalog_settings_mode: bool,
}

#[derive(Debug)]
pub(crate) struct AssistantSystemPromptEditor {
    mode: parchmint_assistant_api::AssistantMode,
    source: Option<String>,
    pub(crate) content: text_editor::Content,
}

impl Clone for AssistantSystemPromptEditor {
    fn clone(&self) -> Self {
        Self {
            mode: self.mode,
            source: self.source.clone(),
            content: text_editor::Content::with_text(&self.content.text()),
        }
    }
}

#[cfg(test)]
mod assistant_system_prompt_tests {
    use super::{ProjectFixture, ProjectMessage as Msg, ProjectWorkspace};
    use parchmint_assistant_api::{AssistantMode, default_system_prompt};

    #[test]
    fn system_prompt_editor_stages_modes_independently_and_restores_full_defaults() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        {
            let settings = workspace.assistant_settings_mut();
            settings.profile.ask_system_prompt = Some(String::new());
            settings.profile.research_system_prompt = Some("Custom Research\n".into());
            settings.saved_profile = settings.profile.clone();
            settings.models = vec![settings.profile.model.clone()];
            settings.models_profile = Some(settings.profile.clone());
        }
        workspace.update(Msg::ToggleAssistantSystemPrompt);
        workspace.update(Msg::EditAssistantSystemPrompt(
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
                std::sync::Arc::new("  My entire Ask prompt\n".into()),
            )),
        ));
        let settings = workspace.assistant_settings();
        assert_eq!(
            settings.profile.ask_system_prompt.as_deref(),
            Some("  My entire Ask prompt\n")
        );
        assert_eq!(
            settings.saved_profile.ask_system_prompt.as_deref(),
            Some("")
        );
        assert!(settings.dirty);
        assert_eq!(settings.models_profile.as_ref(), Some(&settings.profile));
        workspace.update(Msg::SelectAssistantSystemPrompt(AssistantMode::Research));
        assert_eq!(
            workspace
                .assistant_settings()
                .system_prompt_editor
                .as_ref()
                .unwrap()
                .content
                .text(),
            "Custom Research\n"
        );
        workspace.update(Msg::RestoreAssistantSystemPrompt);
        let settings = workspace.assistant_settings();
        assert_eq!(settings.profile.research_system_prompt, None);
        assert_eq!(
            settings.saved_profile.research_system_prompt.as_deref(),
            Some("Custom Research\n")
        );
        assert_eq!(
            settings
                .system_prompt_editor
                .as_ref()
                .unwrap()
                .content
                .text(),
            default_system_prompt(AssistantMode::Research)
        );
        assert_eq!(
            settings.profile.ask_system_prompt.as_deref(),
            Some("  My entire Ask prompt\n")
        );
        workspace.update(Msg::SelectAssistantSystemPrompt(AssistantMode::Ask));
        workspace.update(Msg::RestoreAssistantSystemPrompt);
        assert_eq!(
            workspace
                .assistant_settings()
                .system_prompt_editor
                .as_ref()
                .unwrap()
                .content
                .text(),
            default_system_prompt(AssistantMode::Ask)
        );
        workspace.update(Msg::ToggleAssistantSystemPrompt);
        assert!(
            workspace
                .assistant_settings()
                .system_prompt_editor
                .is_none(),
            "collapsed settings release editor layout state"
        );
    }

    #[test]
    fn system_prompt_editor_preserves_oversized_input_and_reports_error() {
        assert_eq!(
            parchmint_preferences::MAX_ASSISTANT_SYSTEM_PROMPT_BYTES,
            parchmint_assistant_api::MAX_SYSTEM_PROMPT_BYTES
        );
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.assistant_settings_mut().profile.ask_system_prompt = Some(String::new());
        workspace.update(Msg::ToggleAssistantSystemPrompt);
        let oversized = "x".repeat(parchmint_assistant_api::MAX_SYSTEM_PROMPT_BYTES + 1);
        workspace.update(Msg::EditAssistantSystemPrompt(
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
                std::sync::Arc::new(oversized.clone()),
            )),
        ));
        let settings = workspace.assistant_settings();
        assert_eq!(
            settings.profile.ask_system_prompt.as_ref(),
            Some(&oversized)
        );
        assert_eq!(
            settings
                .system_prompt_editor
                .as_ref()
                .unwrap()
                .content
                .text(),
            oversized
        );
        assert!(settings.error.as_deref().unwrap().contains("32 KiB"));
        assert_eq!(settings.saved_profile.ask_system_prompt, None);
        workspace.update(Msg::RestoreAssistantSystemPrompt);
        assert!(workspace.assistant_settings().error.is_none());
    }
}

const MODEL_CATALOG_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const MODEL_CATALOG_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_MODEL_CATALOGS: usize = 8;

/// Only nonsecret connection identity affects discovery; model and budget do not.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AssistantModelCatalogIdentity {
    provider: parchmint_preferences::AssistantProvider,
    endpoint: String,
    authentication: parchmint_preferences::AssistantAuthentication,
    credential_reference: Option<String>,
    credential_binding: Option<String>,
}

impl AssistantModelCatalogIdentity {
    fn of(profile: &parchmint_preferences::AssistantPreferences) -> Self {
        use parchmint_preferences::{AssistantAuthentication, AssistantProvider};
        let (credential_reference, credential_binding) = match profile.authentication {
            AssistantAuthentication::ApiKey => (
                profile.credential_reference.clone(),
                profile.credential_binding.clone(),
            ),
            AssistantAuthentication::ChatGptPlan => (
                profile.chatgpt_credential_reference.clone(),
                profile.chatgpt_account_binding.clone(),
            ),
            AssistantAuthentication::None => (None, None),
        };
        Self {
            provider: profile.provider,
            endpoint: if profile.provider == AssistantProvider::OpenAiCompatible {
                profile.endpoint.trim().trim_end_matches('/').to_owned()
            } else {
                String::new()
            },
            authentication: profile.authentication,
            credential_reference,
            credential_binding,
        }
    }
}

#[derive(Debug, Clone)]
struct AssistantModelCatalog {
    identity: AssistantModelCatalogIdentity,
    models: Vec<String>,
    loaded_at: Option<std::time::Instant>,
    error: Option<(std::time::Instant, String)>,
}

impl AssistantSettingsState {
    pub(crate) fn sync_system_prompt_editor(&mut self) {
        if !self.show_system_prompt {
            return;
        }
        let source = match self.system_prompt_mode {
            parchmint_assistant_api::AssistantMode::Research => {
                &self.profile.research_system_prompt
            }
            _ => &self.profile.ask_system_prompt,
        };
        if self.system_prompt_editor.as_ref().is_some_and(|editor| {
            editor.mode == self.system_prompt_mode && &editor.source == source
        }) {
            return;
        }
        let text = source.clone().unwrap_or_else(|| {
            parchmint_assistant_api::default_system_prompt(self.system_prompt_mode)
        });
        self.system_prompt_editor = Some(AssistantSystemPromptEditor {
            mode: self.system_prompt_mode,
            source: source.clone(),
            content: text_editor::Content::with_text(&text),
        });
    }

    fn set_system_prompt(&mut self, value: Option<String>) {
        let catalog_matches = self.models_profile.as_ref() == Some(&self.profile);
        match self.system_prompt_mode {
            parchmint_assistant_api::AssistantMode::Research => {
                self.profile.research_system_prompt = value
            }
            _ => self.profile.ask_system_prompt = value,
        }
        if catalog_matches {
            self.models_profile = Some(self.profile.clone());
        }
        self.edit_generation = self.edit_generation.saturating_add(1);
        self.dirty = true;
        self.error = self.profile.validate_system_prompts().err();
    }

    fn model_catalog_profile(&self) -> &parchmint_preferences::AssistantPreferences {
        if self.model_catalog_settings_mode {
            &self.profile
        } else {
            &self.saved_profile
        }
    }

    fn present_model_catalog(
        &mut self,
        profile: parchmint_preferences::AssistantPreferences,
        mut models: Vec<String>,
    ) {
        if let Some(index) = models.iter().position(|model| model == &profile.model) {
            let selected = models.remove(index);
            models.insert(0, selected);
        }
        self.models = models;
        self.models_profile = Some(profile);
    }

    /// Present any matching cached choices immediately, then optionally refresh.
    /// The returned generation belongs to one background discovery operation.
    pub(crate) fn begin_model_catalog(
        &mut self,
        settings_mode: bool,
        refresh: bool,
        now: std::time::Instant,
    ) -> Option<(u64, parchmint_preferences::AssistantPreferences)> {
        self.model_catalog_settings_mode = settings_mode;
        let profile = self.model_catalog_profile().clone();
        let identity = AssistantModelCatalogIdentity::of(&profile);
        let cached = self
            .model_catalogs
            .iter()
            .find(|entry| entry.identity == identity)
            .cloned();
        self.models_error = cached
            .as_ref()
            .and_then(|entry| entry.error.as_ref().map(|(_, error)| error.clone()));
        if let Some(entry) = &cached
            && entry.loaded_at.is_some()
        {
            self.present_model_catalog(profile.clone(), entry.models.clone());
        } else {
            self.models.clear();
            self.models_profile = None;
        }
        if self
            .model_catalog_request
            .as_ref()
            .is_some_and(|(_, pending)| *pending == identity)
        {
            self.models_loading = true;
            return None;
        }
        // Switching to a cached profile supersedes the old visible request too.
        self.model_catalog_request = None;
        self.models_loading = false;
        if !refresh
            && cached.as_ref().is_some_and(|entry| {
                entry
                    .loaded_at
                    .is_some_and(|loaded| now.saturating_duration_since(loaded) < MODEL_CATALOG_TTL)
                    || entry.error.as_ref().is_some_and(|(failed, _)| {
                        now.saturating_duration_since(*failed) < MODEL_CATALOG_RETRY_DELAY
                    })
            })
        {
            return None;
        }
        self.model_catalog_generation = self.model_catalog_generation.saturating_add(1);
        let generation = self.model_catalog_generation;
        self.model_catalog_request = Some((generation, identity));
        self.models_loading = true;
        self.models_error = None;
        Some((generation, profile))
    }

    pub(crate) fn finish_model_catalog(
        &mut self,
        generation: u64,
        profile: &parchmint_preferences::AssistantPreferences,
        result: Result<Vec<String>, String>,
        now: std::time::Instant,
    ) {
        let identity = AssistantModelCatalogIdentity::of(profile);
        if self.model_catalog_request.as_ref() != Some(&(generation, identity.clone())) {
            return;
        }
        self.model_catalog_request = None;
        self.models_loading = false;
        let previous = self
            .model_catalogs
            .iter()
            .position(|entry| entry.identity == identity)
            .map(|index| self.model_catalogs.remove(index));
        let mut entry = previous.unwrap_or_else(|| AssistantModelCatalog {
            identity: identity.clone(),
            models: Vec::new(),
            loaded_at: None,
            error: None,
        });
        match result {
            Ok(models) => {
                entry.models = models;
                entry.loaded_at = Some(now);
                entry.error = None;
            }
            Err(error) => entry.error = Some((now, error)),
        }
        let current = self.model_catalog_profile().clone();
        if AssistantModelCatalogIdentity::of(&current) == identity {
            self.models_error = entry.error.as_ref().map(|(_, error)| error.clone());
            if entry.loaded_at.is_some() {
                self.present_model_catalog(current, entry.models.clone());
            } else {
                self.models.clear();
                self.models_profile = None;
            }
        }
        if self.model_catalogs.len() == MAX_MODEL_CATALOGS {
            self.model_catalogs.remove(0);
        }
        self.model_catalogs.push(entry);
    }
}

#[cfg(test)]
mod model_catalog_cache_tests {
    use super::*;
    use parchmint_preferences::{AssistantAuthentication, AssistantProvider};
    use std::time::{Duration, Instant};

    fn populate(state: &mut AssistantSettingsState, now: Instant) {
        let (generation, profile) = state.begin_model_catalog(false, false, now).unwrap();
        state.finish_model_catalog(
            generation,
            &profile,
            Ok(vec!["model-a".into(), "model-b".into()]),
            now,
        );
    }

    #[test]
    fn repeated_opens_and_settings_model_changes_reuse_connection_catalog() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        state.saved_profile.model = "model-a".into();
        state.profile = state.saved_profile.clone();
        populate(&mut state, now);
        assert!(
            state
                .begin_model_catalog(false, false, now + Duration::from_secs(1))
                .is_none()
        );
        assert!(!state.models_loading);
        state.profile.model = "model-b".into();
        state.profile.monthly_budget_cents += 100;
        state.profile.compatible_streaming = true;
        state.dirty = true;
        assert!(
            state
                .begin_model_catalog(true, false, now + Duration::from_secs(2))
                .is_none()
        );
        assert_eq!(state.models[0], "model-b");
        assert_eq!(state.models_profile.as_ref(), Some(&state.profile));
        assert!(
            state
                .begin_model_catalog(false, false, now + Duration::from_secs(3))
                .is_none()
        );
        assert_eq!(state.models[0], "model-a");
        assert_eq!(state.profile.model, "model-b");
    }

    #[test]
    fn pending_discovery_follows_current_picker_context_without_starting_twice() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        state.saved_profile.model = "saved-model".into();
        state.profile.model = "draft-model".into();
        state.dirty = true;
        let (generation, request) = state.begin_model_catalog(true, false, now).unwrap();
        assert!(state.begin_model_catalog(false, false, now).is_none());
        state.finish_model_catalog(
            generation,
            &request,
            Ok(vec!["draft-model".into(), "saved-model".into()]),
            now,
        );
        assert_eq!(state.models[0], "saved-model");
        assert_eq!(state.models_profile.as_ref(), Some(&state.saved_profile));
        assert_eq!(state.profile.model, "draft-model");
    }

    #[test]
    fn plan_account_changes_do_not_reuse_another_accounts_model_access() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        state.saved_profile.authentication = AssistantAuthentication::ChatGptPlan;
        state.saved_profile.chatgpt_credential_reference = Some("plan-registration".into());
        state.saved_profile.chatgpt_account_binding = Some("account-one".into());
        state.profile = state.saved_profile.clone();
        populate(&mut state, now);
        state.profile.credential_reference = Some("separate-api-key".into());
        assert!(state.begin_model_catalog(true, false, now).is_none());
        state.profile.chatgpt_account_binding = Some("account-two".into());
        assert!(state.begin_model_catalog(true, false, now).is_some());
        assert!(state.models.is_empty());
    }

    #[test]
    fn expired_catalog_stays_visible_while_one_refresh_runs_and_errors_back_off() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        populate(&mut state, now);
        let expired = now + MODEL_CATALOG_TTL;
        let (generation, profile) = state.begin_model_catalog(false, false, expired).unwrap();
        assert_eq!(state.models.len(), 2);
        assert!(state.models_loading);
        assert!(state.begin_model_catalog(true, false, expired).is_none());
        assert!(state.begin_model_catalog(false, true, expired).is_none());
        state.finish_model_catalog(
            generation,
            &profile,
            Err("Provider temporarily unavailable".into()),
            expired,
        );
        assert_eq!(state.models.len(), 2);
        assert!(!state.models_loading);
        assert!(state.models_error.is_some());
        assert!(
            state
                .begin_model_catalog(false, false, expired + Duration::from_secs(1))
                .is_none()
        );
        let (retry, profile) = state
            .begin_model_catalog(false, true, expired + Duration::from_secs(2))
            .unwrap();
        state.finish_model_catalog(
            retry,
            &profile,
            Ok(vec!["model-b".into()]),
            expired + Duration::from_secs(3),
        );
        assert_eq!(state.models, ["model-b"]);
        assert!(state.models_error.is_none());
    }

    #[test]
    fn stale_provider_completion_cannot_replace_the_active_catalog_or_clear_loading() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        let (old_generation, old_profile) = state.begin_model_catalog(true, false, now).unwrap();
        state.profile.provider = AssistantProvider::Anthropic;
        let (generation, profile) = state.begin_model_catalog(true, false, now).unwrap();
        state.finish_model_catalog(
            old_generation,
            &old_profile,
            Ok(vec!["wrong-provider".into()]),
            now,
        );
        assert!(state.models_loading);
        assert!(state.models.is_empty());
        state.profile.model = "chosen-model".into();
        state.finish_model_catalog(
            generation,
            &profile,
            Ok(vec!["other-model".into(), "chosen-model".into()]),
            now,
        );
        assert_eq!(state.models[0], "chosen-model");
        assert_eq!(state.models_profile.as_ref(), Some(&state.profile));
    }

    #[test]
    fn connection_changes_require_discovery_and_old_identity_can_be_reused() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        state.saved_profile.provider = AssistantProvider::OpenAiCompatible;
        state.saved_profile.endpoint = "http://localhost:1234/v1".into();
        state.saved_profile.credential_reference = Some("os_first".into());
        state.saved_profile.credential_binding = Some("binding".into());
        state.profile = state.saved_profile.clone();
        populate(&mut state, now);
        let original = state.profile.clone();
        for change in 0..5 {
            state.profile = original.clone();
            match change {
                0 => state.profile.provider = AssistantProvider::Anthropic,
                1 => state.profile.endpoint = "http://localhost:5678/v1".into(),
                2 => state.profile.authentication = AssistantAuthentication::None,
                3 => state.profile.credential_reference = Some("os_replacement".into()),
                _ => state.profile.credential_binding = Some("different-binding".into()),
            }
            assert!(state.begin_model_catalog(true, false, now).is_some());
            assert!(state.models.is_empty());
            assert!(state.models_profile.is_none());
        }
        state.profile = original;
        assert!(state.begin_model_catalog(true, false, now).is_none());
        assert_eq!(state.models.len(), 2);
        assert!(!state.models_loading);
    }

    #[test]
    fn empty_catalogs_and_failures_are_cached_without_reopening_request_storms() {
        let now = Instant::now();
        let mut state = AssistantSettingsState::default();
        let (generation, profile) = state.begin_model_catalog(false, false, now).unwrap();
        state.finish_model_catalog(generation, &profile, Ok(Vec::new()), now);
        assert!(state.begin_model_catalog(false, false, now).is_none());
        let (generation, profile) = state.begin_model_catalog(false, true, now).unwrap();
        state.finish_model_catalog(generation, &profile, Err("Access unavailable".into()), now);
        assert!(state.begin_model_catalog(false, false, now).is_none());
        assert!(state.models_error.is_some());
        assert!(state.begin_model_catalog(false, true, now).is_some());
    }
}

impl Default for AssistantSettingsState {
    fn default() -> Self {
        let profile = parchmint_preferences::AssistantPreferences::default();
        Self {
            plan_requests_blocked: false,
            pending_plan_account: None,
            plan_welcome: false,
            plan_cancel: None,
            confirm_chatgpt: false,
            saved_profile: profile.clone(),
            profile,
            key: Default::default(),
            session_only: false,
            dirty: false,
            busy: false,
            error: None,
            edit_generation: 0,
            show_budget: false,
            show_system_prompt: false,
            system_prompt_mode: parchmint_assistant_api::AssistantMode::Ask,
            system_prompt_editor: None,
            budget_draft: "80.00".into(),
            warning_draft: "60.00".into(),
            reset_draft: "1".into(),
            models: Vec::new(),
            models_profile: None,
            models_loading: false,
            models_error: None,
            model_filter: String::new(),
            model_catalogs: Vec::new(),
            model_catalog_request: None,
            model_catalog_generation: 0,
            model_catalog_settings_mode: false,
        }
    }
}

pub(crate) fn parse_dollars(value: &str) -> Option<u64> {
    let (whole, fractional) = value.trim().split_once('.').unwrap_or((value.trim(), ""));
    if whole.is_empty()
        || fractional.len() > 2
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fractional.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let dollars = whole.parse::<u64>().ok()?;
    let cents = match fractional.len() {
        0 => 0,
        1 => fractional.parse::<u64>().ok()? * 10,
        _ => fractional.parse::<u64>().ok()?,
    };
    dollars.checked_mul(100)?.checked_add(cents)
}

impl AssistantDockTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Check => "Check",
            Self::Research => "Research",
            Self::Notes => "Notes",
        }
    }
}

/// Widget messages at the project-workspace boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum ProjectMessage {
    SelectAssistantTab(AssistantDockTab),
    NewAssistantConversation(AssistantDockTab),
    SelectAssistantConversation {
        tab: AssistantDockTab,
        id: String,
    },
    ToggleAssistantConversationList(AssistantDockTab),
    SetAssistantConversationSearch(String),
    SetAssistantConversationRowMenu(Option<String>),
    OpenAssistantConversationRowMenu {
        id: String,
        point: iced::Point,
    },
    ClearAssistantSelectionAttachment,
    DraftResearchNote {
        conversation_id: String,
    },
    BeginAssistantConversationRenameById(String),
    BeginAssistantConversationDeleteById(String),
    CancelAssistantConversationAction(String),
    ToggleAssistantConversationMenu(AssistantDockTab),
    BeginAssistantConversationRename(AssistantDockTab),
    SetAssistantConversationName {
        tab: AssistantDockTab,
        conversation_id: String,
        name: String,
    },
    CommitAssistantConversationRename {
        tab: AssistantDockTab,
        conversation_id: String,
    },
    BeginAssistantConversationDelete(AssistantDockTab),
    CancelAssistantConversationDelete(AssistantDockTab),
    ConfirmAssistantConversationDelete {
        tab: AssistantDockTab,
        conversation_id: String,
    },
    RestoreAssistantRequest {
        conversation_id: String,
        index: usize,
    },
    AskWithDocumentNotes,
    SetAssistantDraft {
        tab: AssistantDockTab,
        conversation_id: String,
        value: String,
    },
    EditAssistantDraft {
        tab: AssistantDockTab,
        conversation_id: String,
        action: text_editor::Action,
    },
    BrowseAssistantPrompt {
        tab: AssistantDockTab,
        conversation_id: String,
        direction: i32,
    },
    BeginAssistantReference,
    MoveAssistantReference(i32),
    DismissAssistantReference,
    AttachAssistantReference(String),
    ApplyResearchEdit {
        conversation_id: String,
        turn: usize,
    },
    DiscardResearchEdit {
        conversation_id: String,
        turn: usize,
    },
    OpenAssistantReferenceMenu {
        node: String,
        point: iced::Point,
    },
    CloseAssistantReferenceMenu,
    UndoAssistantDraft {
        tab: AssistantDockTab,
        conversation_id: String,
        redo: bool,
    },
    ToggleAssistantContext {
        tab: AssistantDockTab,
        turn: usize,
    },
    ShowEarlierAssistantTurns {
        conversation_id: String,
    },
    ScrollEarlierAssistantTurns {
        conversation_id: String,
        rendered_limit: usize,
        scroll_request: u64,
    },
    ToggleCheckFinding {
        conversation_id: String,
        turn: usize,
        finding: usize,
    },
    SetCheckDecision {
        conversation_id: String,
        turn: usize,
        finding: usize,
        decision: parchmint_domain::ContinuityDecision,
    },
    ProposeCheckEdit {
        conversation_id: String,
        turn: usize,
        finding: usize,
        evidence: usize,
    },
    ApplyCheckEdit {
        conversation_id: String,
    },
    DiscardCheckEdit {
        conversation_id: String,
    },
    ToggleAssistantContextControls(AssistantDockTab),
    SetActiveAssistantContextControls(bool),
    SetAssistantContextScope {
        tab: AssistantDockTab,
        conversation_id: String,
        node: Option<String>,
    },
    SetAssistantSelectionOnly {
        tab: AssistantDockTab,
        conversation_id: String,
        enabled: bool,
    },
    SetAssistantNotes {
        conversation_id: String,
        choice: AssistantNotesChoice,
    },
    ToggleAssistantContextRule {
        tab: AssistantDockTab,
        conversation_id: String,
        node: String,
        rule: AssistantContextRule,
    },
    SubmitAssistant {
        tab: AssistantDockTab,
        conversation_id: String,
    },
    SetAssistantHistoryAway {
        conversation_id: String,
        scroll_request: u64,
        away: bool,
    },
    JumpToLatestAssistant {
        conversation_id: String,
    },
    CancelAssistant {
        tab: AssistantDockTab,
        conversation_id: String,
    },
    BeginClearAssistant,
    CancelClearAssistant,
    ConfirmClearAssistant,
    RetryAssistantHistory,
    BeginResearchImport {
        conversation_id: String,
        turn: usize,
    },
    BeginManualResearchImport,
    SetResearchSourceUrl(String),
    SetResearchImportTitle(String),
    EditResearchImportBody(text_editor::Action),
    SetResearchImportDestination(String),
    SetResearchImportForm(ResearchImportForm),
    SelectResearchOriginal(usize),
    ResumeResearchImport,
    CancelResearchImport,
    ConfirmResearchImport,
    SetAssistantProvider(parchmint_preferences::AssistantProvider),
    SetAssistantModel(String),
    SetAssistantModelPickerOpen(bool),
    SetAssistantSettingsModelPickerOpen(bool),
    RefreshAssistantModels {
        settings_mode: bool,
    },
    ChooseAssistantModel(String),
    FilterAssistantModels(String),
    SetAssistantEndpoint(String),
    SetAssistantAuthentication(parchmint_preferences::AssistantAuthentication),
    SetAssistantFunctionTools(bool),
    SetAssistantStreaming(bool),
    SetAssistantKey(AssistantSecretDraft),
    SetAssistantSessionOnly(bool),
    BeginChatGptAccountConnection(String),
    RetryChatGptPlan,
    DismissChatGptWelcome,
    BeginChatGptPlanConnection,
    CancelChatGptPlanConnection,
    ConnectChatGptPlan,
    DisconnectChatGptPlan,
    SaveAssistantSettings,
    RemoveAssistantKey,
    ToggleAssistantBudget,
    ToggleAssistantSystemPrompt,
    SelectAssistantSystemPrompt(parchmint_assistant_api::AssistantMode),
    EditAssistantSystemPrompt(text_editor::Action),
    RestoreAssistantSystemPrompt,
    SetAssistantBudget(String),
    SetAssistantWarning(String),
    SetAssistantResetDay(String),
    NewDraft(EditorPane),
    FormatScratch {
        pane: EditorPane,
        id: String,
        command: crate::FormattingCommand,
    },
    EditScratch {
        pane: EditorPane,
        id: String,
        action: text_editor::Action,
    },
    SetDraftTitle(String),
    SetDraftParent(String),
    ToggleDraftFolder(String),
    ConfirmFileDraft,
    SaveClosingDraft,
    DiscardClosingDraft,
    ShowExplorer,
    ShowGlobalSearch,
    SelectHierarchy {
        node_id: String,
        gesture: SelectionGesture,
    },
    ToggleHierarchyExpanded(String),
    ToggleCardsExpanded(String),
    FinishCardsGroupDisclosure(String),
    ToggleCardDetails(String),
    SetCardsSection(String),
    SelectAndToggleHierarchyExpanded(String),
    NavigateExplorer(ExplorerNavigation),
    SetExplorerViewport {
        offset: f32,
        height: f32,
    },
    RequestCreateHierarchy {
        parent_id: String,
        kind: HierarchyItemKind,
    },
    DeleteSelection,
    PreviewHierarchyNode(String),
    OpenHierarchyNode(String),
    OpenAssistantPassage(Box<parchmint_assistant_api::ContextPassage>),
    OpenHierarchyNodeInCompanion(String),
    BeginHierarchyRename(String),
    SetHierarchyRenameDraft(String),
    CommitHierarchyRename,
    BeginOutlineField {
        node_id: String,
        field_id: Option<String>,
    },
    EndOutlineField {
        node_id: String,
        field_id: Option<String>,
    },
    CommitOutlineHierarchyRename,
    CancelHierarchyRename,
    SetSynopsis {
        node_id: String,
        synopsis: String,
    },
    /// Applies one local multiline-editor action before emitting the existing
    /// synopsis persistence effect.
    EditSynopsis {
        node_id: String,
        action: text_editor::Action,
    },
    EditMetadata {
        node_id: String,
        field_id: String,
        action: text_editor::Action,
    },
    SetMetadataValue {
        node_id: String,
        field_id: String,
        value: String,
    },
    /// Compatibility intent for the two applicability controls. This cannot
    /// produce a zero-target definition: clearing the final target is ignored.
    SetMetadataApplicability {
        field_id: String,
        applies_to_documents: bool,
    },
    SelectMetadataField(String),
    /// Opens an unsaved field-name draft. See `CommitNewMetadataField`.
    CreateMetadataField,
    SetNewMetadataFieldLabel(String),
    CommitNewMetadataField,
    CancelNewMetadataField,
    UpdateMetadataField {
        field_id: String,
        label: String,
        description: Option<String>,
        applicability: MetadataFieldApplicability,
        text_kind: MetadataFieldTextKind,
        default_value: Option<String>,
        visible_on_cards: bool,
    },
    ReorderMetadataField {
        field_id: String,
        target_index: usize,
    },
    BeginMetadataFieldDrag(String),
    SetMetadataFieldDragTarget(Option<(usize, bool)>),
    CommitMetadataFieldDrag,
    CancelMetadataFieldDrag,
    RequestDeleteMetadataField(String),
    ConfirmDeleteMetadataField,
    SelectStyle(String),
    CreateStyle,
    RenameStyle {
        style_id: String,
        display_name: String,
    },
    SetStyleInheritance {
        style_id: String,
        inherits: Option<String>,
    },
    SetStyleProperties {
        style_id: String,
        properties: StyleProperties,
    },
    EditStyleProperty {
        style_id: String,
        property: StyleProperty,
        value: String,
    },
    SetStyleProperty {
        style_id: String,
        property: StyleProperty,
        value: String,
    },
    RequestDeleteStyle(String),
    ResetStyle(String),
    ConfirmDeleteStyle,
    ActivateCard(String),
    SetCardsScroll(f32),
    BeginCardDrag {
        source_id: String,
        grab_offset: Point,
        width: f32,
    },
    BeginHierarchyDrag {
        source_id: String,
        gesture: SelectionGesture,
    },
    PreviewHierarchyDrop {
        surface: HierarchySurface,
        destination: Option<DragDestination>,
    },
    LeaveHierarchySurface(HierarchySurface),
    SetDragDestination(Option<DragDestination>),
    ClearDragDestination(DragDestination),
    CommitHierarchyDrag,
    CancelHierarchyDrag,
    OpenHierarchyContextMenu {
        node_id: String,
        point: Point,
    },
    OpenCommentContextMenu {
        thread_id: String,
        resolved: bool,
        point: Point,
    },
    OpenTabContextMenu {
        pane: crate::EditorPane,
        document_id: String,
        point: Point,
    },
    CloseHierarchyContextMenu,
    DropHierarchy {
        source_id: String,
        destination: DragDestination,
    },
    CopySelection,
    CutSelection,
    CancelCut,
    UndoProject,
    RedoProject,
    PasteSelection {
        destination: DragDestination,
    },
    SetGlobalSearchQuery(String),
    ToggleGlobalReplace,
    ToggleSearchDocument(String),
    FinishSearchDisclosure(String),
    FinishSearchResultsExit,
    OpenCommentDetails(String),
    SetGlobalReplacement(String),
    SetGlobalSearchOptions {
        case_sensitive: bool,
        whole_word: bool,
    },
    SetGlobalSearchScroll(f32),
    NavigateGlobalSearchResult(String),
    OpenReplacementPreview,
    SetReplacementIncluded {
        node_id: String,
        included: bool,
    },
    CloseReplacementPreview,
    ApplyReplacement,
    SetHistoryDocumentFilter(Option<String>),
    SetHistoryGroupFilter(String),
    ToggleHistorySection(String),
    SetHistoryScroll(f32),
    SelectHistoryCheckpoint(String),
    SelectHistoryOriginal(String),
    SetNamedSnapshotDraft(String),
    RequestNamedSnapshot(String),
    RequestHistoryRestore {
        checkpoint_id: String,
    },
    ConfirmHistoryRestore,
    RequestHistoryReinitialize,
    ConfirmHistoryReinitialize,
    HistoryMaintenanceLoaded(HistoryMaintenanceStatus),
    HistoryReinitialized(String),
    DismissModal,
    SaveSettingsManager,
    ConfirmDiscardSettings,
    KeepEditingSettings,
    SelectRecentlyDeleted(String),
    RestoreDeleted(String),
    SetAppearance(AppearanceMode),
    SetReducedMotion(bool),
    SetUiZoom(u16),
    RecordShortcut(String),
    CancelShortcutRecording,
    SetShortcutQuery(String),
    ClearShortcut(String),
    ResetShortcut(String),
    ResetAllShortcuts,
    SelectSettingsCategory(SettingsCategory),
    ManageSettings(SettingsCategory),
    SelectDictionaryScope(DictionaryScope),
    EditDictionaryWord(String),
    SetDictionaryQuery(String),
    AddDictionaryWord,
    RemoveDictionaryWord(String),
    BrowseExportDestination,
    SetExportDestination(Option<String>),
    SetExportNumbering(bool),
    SetExportTitleSetting(ProjectExportSetting),
    SetExportPageBreak(bool),
    StartExport,
    CancelExport,
    OpenExportResult,
    RevealExportResult,
    ExportProgress {
        completed: u64,
        total: u64,
    },
    ExportSucceeded(ExportArtifact),
    ExportPlanning,
    ExportCommitting,
    ExportCancelled,
    ExportFailed(String),
    /// A mounted editor changed without changing the project-tree revision.
    MarkEditorDirty,
    MarkDirty(u64),
    StartSave(u64),
    SaveCompleted(u64),
    SaveFailed(String),
    RequestClose,
    RetryCloseSave,
    CancelClose,
    SetContentState(ContentState),
    ToggleRecoveryDetails,
    AcceptRecovery,
    DiscardRecovery,
    RetryRecovery,
    RecoveryDurablySaved,
}

/// Integration effects translated into application/service calls.
#[derive(Debug, Clone, PartialEq)]
pub enum ProjectEffect {
    SetContinuityDecision {
        record: Box<parchmint_domain::ContinuityDecisionRecord>,
        expected: Option<Box<parchmint_domain::ContinuityDecisionRecord>>,
    },
    ImportResearch {
        nonce: [u8; 16],
        parent_id: String,
        title: String,
        question: String,
        answer: String,
        sources: Vec<parchmint_assistant_api::WebCitation>,
        form: ResearchImportForm,
        retrieved_at: u64,
    },
    LoadCommentDocuments(Vec<String>),
    CreateDraft {
        pane: EditorPane,
        scratch_id: String,
    },
    FileDraft {
        node_id: String,
        title: String,
        parent_id: String,
    },
    OpenDocumentInPrimary(String),
    NavigateAssistantPassage {
        source: Box<parchmint_assistant_api::ContextPassage>,
        mount_generation: u64,
        interaction_generation: u64,
    },
    ReturnToWriting {
        document_id: String,
        session: parchmint_editor_api::SharedEditorSession,
        revision: parchmint_editor_api::EditorRevision,
        selection: parchmint_editor_api::EditorSelection,
        scroll_y: f32,
        mount_generation: u64,
        interaction_generation: u64,
    },
    OpenDocumentInCompanion(String),
    CreateHierarchy {
        parent_id: String,
        kind: HierarchyItemKind,
        title: String,
    },
    DeleteHierarchy(Vec<String>),
    DiscardDraft(String),
    MoveHierarchy {
        node_ids: Vec<String>,
        destination: DragDestination,
    },
    PasteCopiedSubtrees {
        node_ids: Vec<String>,
        destination: DragDestination,
    },
    PasteCutSubtrees {
        node_ids: Vec<String>,
        destination: DragDestination,
    },
    UndoProject,
    RedoProject,
    CommitNodeTitle {
        node_id: String,
        title: String,
    },
    CommitSynopsis {
        node_id: String,
        synopsis: String,
    },
    CommitMetadataValue {
        node_id: String,
        field_id: String,
        value: String,
    },
    UpsertMetadataField(MetadataFieldDefinition),
    ReorderMetadataField {
        field_id: String,
        target_index: usize,
    },
    DeleteMetadataField(String),
    UpsertStyle(StyleDefinition),
    LoadGlobalDictionary,
    UpdateGlobalDictionaryWord {
        word: String,
        add: bool,
    },
    UpdateDictionaryWord {
        word: String,
        add: bool,
    },
    DeleteStyle(String),
    SearchProject {
        query: String,
        case_sensitive: bool,
        whole_word: bool,
        generation: u64,
    },
    NavigateSearchResult {
        match_id: String,
        revalidate_revision: bool,
    },
    BuildReplacementPreview {
        query_generation: u64,
        captured_project_revision: u64,
        replacement: String,
    },
    ApplyGlobalReplacement {
        captured_project_revision: u64,
        included_match_ids: Vec<String>,
        replacement: String,
    },
    CreateNamedSnapshot(String),
    PreviewHistory(String),
    PreviewDeleted {
        node_id: String,
        checkpoint_id: String,
        document_id: String,
    },
    RestoreHistory {
        checkpoint_id: String,
        scope: HistoryRestoreScope,
    },
    ReinitializeHistory,
    RestoreDeletedSubtree {
        node_id: String,
        location: RestoreLocation,
    },
    ApplyAppearanceToAllWindows(AppearanceMode),
    SetProjectExportSettings(ProjectExportSettings),
    ExportEntireManuscript {
        number_documents: bool,
        source_revision: u64,
    },
    ChooseExportDestination,
    CancelExport,
    OpenExportResult(ExportArtifactToken),
    RevealExportResult(ExportArtifactToken),
    SaveThroughRevision(u64),
    FocusRecoveredEditor,
    ReconcileRecovery,
    DiscardRecovery,
}

/// Project-facing presentation model integrated with the mounted editor model.
#[derive(Debug, Clone)]
pub struct ProjectWorkspace {
    assistant_tab: AssistantDockTab,
    last_assistant_tab: AssistantDockTab,
    assistant_settings: AssistantSettingsState,
    assistant_threads: BTreeMap<AssistantDockTab, AssistantThread>,
    assistant_archived_threads: BTreeMap<String, (AssistantDockTab, AssistantThread)>,
    assistant_return: Option<AssistantReturnLocation>,
    assistant_history_error: Option<String>,
    assistant_history_touched: bool,
    assistant_history_check_pending: bool,
    research_originals: BTreeMap<String, Vec<ResearchOriginalView>>,
    continuity_decisions:
        BTreeMap<parchmint_domain::CheckDecisionId, parchmint_domain::ContinuityDecisionRecord>,
    session: u64,
    project_id: Option<parchmint_domain::ProjectId>,
    project_revision: u64,
    project_title: String,
    sidebar: SidebarSurface,
    explorer: ExplorerState,
    tree_clipboard: Option<TreeClipboard>,
    cards_section: String,
    cards_expanded: BTreeSet<String>,
    cards_disclosures: BTreeMap<String, crate::motion::Disclosure>,
    card_details_expanded: BTreeSet<String>,
    cards_scroll_offset: f32,
    explorer_scroll_offset: f32,
    explorer_viewport_height: f32,
    explorer_viewport_measured: bool,
    pub(crate) card_positions: crate::motion::Positions,
    pub(crate) card_field_positions: crate::motion::Positions,
    cards_measurements: RefCell<BTreeMap<String, (u64, f32)>>,
    cards_grid_cache: RefCell<Option<(u64, Rc<CardsGridLayout>)>>,
    cards_word_counts_cache: RefCell<Option<Rc<BTreeMap<String, usize>>>>,
    cards_drag_destination: Option<DragDestination>,
    pointer_drag: Option<HierarchyPointerDrag>,
    drop_preview: Option<ExplorerState>,
    comment_context: Option<(String, bool, Point)>,
    tab_context: Option<(crate::EditorPane, String, Point)>,
    hierarchy_context_menu: Option<String>,
    hierarchy_context_point: Point,
    hierarchy_rename: Option<HierarchyRename>,
    outline_field: Option<(String, Option<String>)>,
    pending_hierarchy_creation: Option<PendingHierarchyCreation>,
    draft_expanded: BTreeSet<String>,
    completed_hierarchy_creation: Option<(String, bool)>,
    open_created_after_rename: Option<String>,
    last_activated_document: Option<String>,
    synopsis_editors: BTreeMap<String, text_editor::Content>,
    /// Locally authored Synopsis text which has not yet been observed in an
    /// authoritative snapshot. This keeps an earlier asynchronous completion
    /// from replacing a newer editor draft.
    synopsis_drafts: BTreeMap<String, String>,
    metadata_values: BTreeMap<(String, String), String>,
    metadata_editors: BTreeMap<(String, String), text_editor::Content>,
    metadata_drafts: BTreeMap<(String, String), String>,
    settings: SettingsState,
    global_search: GlobalSearchState,
    replacement_preview: ReplacementPreviewState,
    history: HistoryState,
    recently_deleted: RecentlyDeletedState,
    export: ExportViewState,
    save: SaveViewState,
    content_state: ContentState,
    recovery: RecoveryState,
    modal: Option<ProjectModal>,
    settings_manager: Option<SettingsCategory>,
    settings_baseline: Option<SettingsState>,
    settings_effects: Vec<ProjectEffect>,
    pub(crate) settings_cancel_pending: bool,
    close_after_filing: Option<(EditorPane, String)>,
    close_after_promotion: Option<(EditorPane, String)>,
    editor: EditorWorkspace,
    pending: BTreeMap<ProjectTask, ProjectTaskTicket>,
    next_request: u64,
}

impl ProjectWorkspace {
    pub fn from_fixture(fixture: ProjectFixture) -> Self {
        let sidebar = if fixture == ProjectFixture::GlobalSearch {
            SidebarSurface::GlobalSearch
        } else {
            SidebarSurface::Explorer
        };
        let content_state = if fixture == ProjectFixture::ErrorRecovery {
            ContentState::Recovery
        } else {
            ContentState::Ready
        };
        let mut global_search = GlobalSearchState::default();
        if fixture == ProjectFixture::GlobalSearch {
            global_search.query = "river".to_owned();
            global_search.append_results(vec![GlobalSearchResult {
                document_id: "chapter-one".to_owned(),
                match_id: "chapter-one-match-1".to_owned(),
                prefix: "beside the ".to_owned(),
                matching_text: "river".to_owned(),
                suffix: ", the path".to_owned(),
                indexed_revision: 1,
            }]);
            global_search.complete = true;
        }
        let history = HistoryState {
            checkpoints: vec![
                HistoryCheckpointRow {
                    checkpoint_id: "snapshot-draft-two".to_owned(),
                    sequence: 2,
                    category: HistoryCheckpointCategory::NamedSnapshot,
                    affected_document_ids: vec!["chapter-one".to_owned()],
                    name: Some("Draft Two".to_owned()),
                    recorded_at_unix_millis: Some(1_725_000_000_000),
                },
                HistoryCheckpointRow {
                    checkpoint_id: "autosave-17".to_owned(),
                    sequence: 1,
                    category: HistoryCheckpointCategory::Autosave,
                    affected_document_ids: vec!["chapter-one".to_owned()],
                    name: None,
                    recorded_at_unix_millis: Some(1_724_999_700_000),
                },
            ],
            ..HistoryState::default()
        };
        let explorer = ExplorerState::fixture();
        Self {
            assistant_tab: AssistantDockTab::Notes,
            last_assistant_tab: AssistantDockTab::Ask,
            assistant_settings: AssistantSettingsState::default(),
            assistant_threads: BTreeMap::new(),
            assistant_archived_threads: BTreeMap::new(),
            assistant_return: None,
            assistant_history_error: None,
            assistant_history_touched: false,
            assistant_history_check_pending: false,
            research_originals: BTreeMap::new(),
            continuity_decisions: BTreeMap::new(),
            session: 37,
            project_id: None,
            project_revision: 1,
            project_title: "The Glass Harbor".to_owned(),
            sidebar,
            cards_expanded: explorer.nodes.keys().cloned().collect(),
            cards_disclosures: BTreeMap::new(),
            card_details_expanded: BTreeSet::new(),
            explorer,
            tree_clipboard: None,
            cards_section: "manuscript".to_owned(),
            cards_scroll_offset: 0.0,
            explorer_scroll_offset: 0.0,
            explorer_viewport_height: 720.0,
            explorer_viewport_measured: false,
            card_positions: crate::motion::Positions::default(),
            card_field_positions: crate::motion::Positions::default(),
            cards_measurements: RefCell::default(),
            cards_grid_cache: RefCell::default(),
            cards_word_counts_cache: RefCell::default(),
            cards_drag_destination: Some(DragDestination::BeforeSibling(
                "chapter-three".to_owned(),
            )),
            pointer_drag: None,
            drop_preview: None,
            comment_context: None,
            tab_context: None,
            hierarchy_context_menu: None,
            hierarchy_context_point: Point::default(),
            hierarchy_rename: None,
            outline_field: None,
            pending_hierarchy_creation: None,
            draft_expanded: BTreeSet::new(),
            completed_hierarchy_creation: None,
            open_created_after_rename: None,
            last_activated_document: None,
            synopsis_editors: BTreeMap::new(),
            synopsis_drafts: BTreeMap::new(),
            metadata_editors: BTreeMap::new(),
            metadata_drafts: BTreeMap::new(),
            metadata_values: BTreeMap::from([(
                ("chapter-one".to_owned(), "field-17".to_owned()),
                "first person".to_owned(),
            )]),
            settings: SettingsState::fixture(),
            global_search,
            replacement_preview: ReplacementPreviewState::fixture(),
            history,
            recently_deleted: RecentlyDeletedState::fixture(),
            export: ExportViewState::default(),
            save: SaveViewState::fixture(),
            content_state,
            recovery: RecoveryState {
                accepted: false,
                durable_save_completed: false,
                accepted_records: 1,
                affected_documents: Vec::new(),
                isolation: None,
                error: None,
                resolving: false,
                details_expanded: false,
            },
            modal: None,
            settings_manager: None,
            settings_baseline: None,
            settings_effects: Vec::new(),
            settings_cancel_pending: false,
            close_after_filing: None,
            close_after_promotion: None,
            editor: EditorWorkspace::from_fixture(EditorFixture::DualPane),
            pending: BTreeMap::new(),
            next_request: 0,
        }
    }

    /// Hydrates a production workspace from one authoritative project snapshot.
    pub fn from_snapshot(snapshot: &ProjectSnapshot) -> Self {
        let explorer = ExplorerState::from_project(&snapshot.project);
        let settings = SettingsState::from_project(&snapshot.project, AppearanceMode::System);
        let metadata_values = metadata_values_from_project(&snapshot.project);
        let recently_deleted = RecentlyDeletedState::from_snapshot(snapshot);
        let mut export = ExportViewState::default();
        export.reconcile_project(&snapshot.project);
        let has_live_documents = explorer
            .nodes
            .values()
            .any(|node| node.kind == HierarchyNodeKind::Document);
        Self {
            assistant_tab: AssistantDockTab::Notes,
            last_assistant_tab: AssistantDockTab::Ask,
            assistant_settings: AssistantSettingsState::default(),
            assistant_threads: BTreeMap::new(),
            assistant_archived_threads: BTreeMap::new(),
            assistant_return: None,
            assistant_history_error: None,
            assistant_history_touched: false,
            assistant_history_check_pending: false,
            research_originals: research_originals_from_project(&snapshot.project),
            continuity_decisions: snapshot.project.continuity_decisions.clone(),
            session: 0,
            project_id: Some(snapshot.project.id),
            project_revision: snapshot.project.revision.value(),
            project_title: snapshot.project.display_title.clone(),
            sidebar: SidebarSurface::Explorer,
            cards_expanded: explorer.nodes.keys().cloned().collect(),
            cards_disclosures: BTreeMap::new(),
            card_details_expanded: BTreeSet::new(),
            explorer,
            tree_clipboard: None,
            cards_section: stable_id_string(ProjectSection::Manuscript.root_id().as_bytes()),
            cards_scroll_offset: 0.0,
            explorer_scroll_offset: 0.0,
            explorer_viewport_height: 720.0,
            explorer_viewport_measured: false,
            card_positions: crate::motion::Positions::default(),
            card_field_positions: crate::motion::Positions::default(),
            cards_measurements: RefCell::default(),
            cards_grid_cache: RefCell::default(),
            cards_word_counts_cache: RefCell::default(),
            cards_drag_destination: None,
            pointer_drag: None,
            drop_preview: None,
            comment_context: None,
            tab_context: None,
            hierarchy_context_menu: None,
            hierarchy_context_point: Point::default(),
            hierarchy_rename: None,
            outline_field: None,
            pending_hierarchy_creation: None,
            draft_expanded: BTreeSet::new(),
            completed_hierarchy_creation: None,
            open_created_after_rename: None,
            last_activated_document: None,
            synopsis_editors: BTreeMap::new(),
            synopsis_drafts: BTreeMap::new(),
            metadata_editors: BTreeMap::new(),
            metadata_drafts: BTreeMap::new(),
            metadata_values,
            settings,
            global_search: GlobalSearchState::default(),
            replacement_preview: ReplacementPreviewState {
                open: false,
                nodes: BTreeMap::new(),
                captured_project_revision: snapshot.project.revision.value(),
                captured_query_generation: 0,
                validation: ReplacementPreviewValidation::Draft,
            },
            history: HistoryState::default(),
            recently_deleted,
            export,
            save: SaveViewState {
                state: SaveState::SavedThrough(snapshot.project.revision.value()),
                recovery_intact: true,
                close_waiting: false,
            },
            content_state: if has_live_documents {
                ContentState::Ready
            } else {
                ContentState::Empty
            },
            recovery: RecoveryState {
                accepted: false,
                durable_save_completed: false,
                accepted_records: 0,
                affected_documents: Vec::new(),
                isolation: None,
                error: None,
                resolving: false,
                details_expanded: false,
            },
            modal: None,
            settings_manager: None,
            settings_baseline: None,
            settings_effects: Vec::new(),
            settings_cancel_pending: false,
            close_after_filing: None,
            close_after_promotion: None,
            editor: EditorWorkspace::from_snapshot(snapshot),
            pending: BTreeMap::new(),
            next_request: 0,
        }
    }

    /// Reconciles authoritative project/document data while retaining live UI state.
    pub(crate) fn set_global_dictionary_words(&mut self, words: Vec<String>) {
        self.settings.dictionaries.global_words = Some(words);
        self.settings
            .dictionaries
            .confirm_saved_word(DictionaryScope::Global);
    }

    pub fn reconcile_snapshot(&mut self, snapshot: &ProjectSnapshot) {
        self.cards_grid_cache.get_mut().take();
        self.cards_word_counts_cache.get_mut().take();
        self.drop_preview = None;
        let prior_node_ids = self.explorer.nodes.keys().cloned().collect::<BTreeSet<_>>();
        self.project_id = Some(snapshot.project.id);
        self.project_revision = snapshot.project.revision.value();
        self.project_title = snapshot.project.display_title.clone();
        self.research_originals = research_originals_from_project(&snapshot.project);
        self.continuity_decisions = snapshot.project.continuity_decisions.clone();
        self.explorer.reconcile_project(&snapshot.project);
        self.card_details_expanded
            .retain(|id| self.explorer.nodes.contains_key(id));
        self.cards_expanded
            .retain(|id| self.explorer.nodes.contains_key(id));
        self.cards_expanded.extend(
            self.explorer
                .nodes
                .keys()
                .filter(|id| !prior_node_ids.contains(*id))
                .cloned(),
        );
        self.begin_rename_for_created_hierarchy(&prior_node_ids);
        self.mount_creation_draft();
        self.reconcile_synopsis_editors();
        self.metadata_values = metadata_values_from_project(&snapshot.project);
        self.metadata_drafts.retain(|(node, field), value| {
            self.explorer.nodes.contains_key(node)
                && snapshot
                    .project
                    .metadata
                    .iter()
                    .any(|definition| stable_id_string(definition.id.as_bytes()) == *field)
                && self.metadata_values.get(&(node.clone(), field.clone())) != Some(value)
        });
        self.metadata_values.extend(self.metadata_drafts.clone());
        let selected_category = self.settings.selected_category;
        let selected_detail = self.settings.selected_detail.clone();
        let new_metadata_field = self.settings.new_metadata_field.clone();
        let dictionary_scope = self.settings.dictionaries.selected_scope;
        let global_words = self.settings.dictionaries.global_words.take();
        let dictionary_draft = std::mem::take(&mut self.settings.dictionaries.word_draft);
        let dictionary_query = std::mem::take(&mut self.settings.dictionaries.query);
        let submitted_word = self.settings.dictionaries.submitted_word.take();
        let keybindings = self.settings.keybindings.clone();
        let shortcut_recording = self.settings.shortcut_recording.clone();
        let shortcut_query = self.settings.shortcut_query.clone();
        let shortcut_error = self.settings.shortcut_error.clone();
        let shortcuts_busy = self.settings.shortcuts_busy;
        let ui_zoom_percent = self.settings.ui_zoom_percent;
        let style_property_drafts = std::mem::take(&mut self.settings.style_property_drafts);
        let settings_draft = self
            .settings_baseline
            .as_ref()
            .map(|_| self.settings.clone());
        self.settings = SettingsState::from_project(&snapshot.project, self.settings.appearance);
        if let Some(draft) = settings_draft {
            self.settings_baseline = Some(self.settings.clone());
            self.settings.metadata_definitions = draft.metadata_definitions;
            self.settings.metadata_order = draft.metadata_order;
            self.settings.style_definitions = draft.style_definitions;
            self.settings.style_order = draft.style_order;
        }
        self.settings.keybindings = keybindings;
        self.settings.shortcut_recording = shortcut_recording;
        self.settings.shortcut_query = shortcut_query;
        self.settings.shortcut_error = shortcut_error;
        self.settings.shortcuts_busy = shortcuts_busy;
        self.settings.dictionaries.selected_scope = dictionary_scope;
        self.settings.dictionaries.global_words = global_words;
        self.settings.dictionaries.word_draft = dictionary_draft;
        self.settings.dictionaries.query = dictionary_query;
        self.settings.dictionaries.submitted_word = submitted_word;
        self.settings
            .dictionaries
            .confirm_saved_word(DictionaryScope::Project);
        self.settings.selected_category = selected_category;
        self.settings.new_metadata_field = new_metadata_field;
        self.settings.ui_zoom_percent = ui_zoom_percent;
        self.settings.style_property_drafts = style_property_drafts
            .into_iter()
            .filter(|((id, _), _)| self.settings.style_definitions.contains_key(id))
            .collect();
        self.settings.selected_detail = selected_detail.filter(|detail| match detail {
            SettingsDetail::MetadataField(id) => {
                self.settings.metadata_definitions.contains_key(id)
            }
            SettingsDetail::NewMetadataField => self.settings.new_metadata_field.is_some(),
            SettingsDetail::Style(id) => self.settings.style_definitions.contains_key(id),
        });
        self.recently_deleted.reconcile_snapshot(snapshot);
        self.export.reconcile_project(&snapshot.project);
        self.editor.reconcile_snapshot(snapshot);
        self.prune_assistant_return();

        if !self.explorer.nodes.contains_key(&self.cards_section) {
            self.cards_section = stable_id_string(ProjectSection::Manuscript.root_id().as_bytes());
        }
        self.cards_drag_destination =
            self.cards_drag_destination
                .take()
                .filter(|destination| match destination {
                    DragDestination::BeforeSibling(id)
                    | DragDestination::AfterSibling(id)
                    | DragDestination::IntoGroup(id) => self.explorer.nodes.contains_key(id),
                    DragDestination::EditorPane(_) => true,
                });
        self.reconcile_pointer_drag();
        if let Some(destination) = self.pointer_drag.as_ref().and_then(|drag| {
            (drag.surface == Some(HierarchySurface::Cards))
                .then(|| drag.destination.clone())
                .flatten()
        }) {
            let preview = self.projected_drop(&destination);
            if let Some(drag) = self.pointer_drag.as_mut() {
                if preview.is_none() {
                    drag.destination = None;
                    self.cards_drag_destination = None;
                }
                drag.preview = preview;
            }
        }
        self.hierarchy_context_menu = self
            .hierarchy_context_menu
            .take()
            .filter(|node| self.explorer.nodes.contains_key(node));
        self.hierarchy_rename = self
            .hierarchy_rename
            .take()
            .filter(|rename| self.explorer.nodes.contains_key(&rename.node_id));
        if self
            .last_activated_document
            .as_deref()
            .is_some_and(|id| !self.explorer.contains_document(id))
        {
            self.last_activated_document = None;
        }
        self.global_search
            .results
            .retain(|result| self.explorer.contains_document(&result.document_id));
        if self.replacement_preview.open
            && self.replacement_preview.captured_project_revision != self.project_revision
        {
            self.replacement_preview.mark_failed(
                "The project changed after this replacement preview was captured. Revalidate the selected matches before applying."
                    .to_owned(),
            );
        }
        if self
            .history
            .active_document_filter
            .as_deref()
            .is_some_and(|id| !self.explorer.contains_document(id))
        {
            self.history.active_document_filter = None;
            self.history.invalidate_timeline_layout();
        }
        if matches!(
            &self.modal,
            Some(ProjectModal::DeleteMetadataField { field_id })
                if !self.settings.metadata_definitions.contains_key(field_id)
        ) {
            self.modal = None;
        }
        if matches!(
            &self.modal,
            Some(ProjectModal::DeleteStyle { style_id })
                if !self.settings.style_definitions.contains_key(style_id)
        ) {
            self.modal = None;
        }
        self.pending
            .retain(|_, ticket| ticket.captured_project_revision == self.project_revision);
        self.sync_metadata_editors();
    }

    pub fn project_title(&self) -> &str {
        if !self.project_title.trim().is_empty() {
            self.project_title.as_str()
        } else {
            "Untitled Project"
        }
    }

    pub const fn sidebar_surface(&self) -> SidebarSurface {
        self.sidebar
    }

    pub(crate) fn displayed_explorer(&self) -> &ExplorerState {
        self.pointer_drag
            .as_ref()
            .and_then(|drag| drag.preview.as_ref())
            .or(self.drop_preview.as_ref())
            .unwrap_or(&self.explorer)
    }

    pub(crate) fn outline_field_is_editing(&self, node: &str, field: Option<&str>) -> bool {
        self.pointer_drag.is_none()
            && self
                .outline_field
                .as_ref()
                .is_some_and(|(id, key)| id == node && key.as_deref() == field)
    }

    pub(crate) fn hierarchy_drag_is_card(&self) -> bool {
        self.pointer_drag
            .as_ref()
            .is_some_and(|drag| drag.from_card)
    }

    pub(crate) fn card_drag_geometry(&self) -> (Point, f32) {
        self.pointer_drag
            .as_ref()
            .map_or((Point::new(20.0, 20.0), 320.0), |drag| {
                (drag.grab_offset, drag.card_width)
            })
    }

    pub(crate) fn dragged_subtree_contains(&self, id: &str) -> bool {
        self.pointer_drag.is_some()
            && self
                .explorer
                .normalized_selected_ids()
                .iter()
                .any(|source| *source == id || self.explorer.is_ancestor(source, id))
    }

    fn reconcile_pointer_drag(&mut self) {
        let Some(drag) = self.pointer_drag.take() else {
            return;
        };
        let valid = self.explorer.nodes.contains_key(&drag.source_id)
            && drag
                .destination
                .as_ref()
                .is_none_or(|destination| match destination {
                    DragDestination::BeforeSibling(id)
                    | DragDestination::AfterSibling(id)
                    | DragDestination::IntoGroup(id) => self.explorer.nodes.contains_key(id),
                    DragDestination::EditorPane(_) => true,
                });
        if valid {
            self.pointer_drag = Some(drag);
        } else {
            self.restore_drag_collapsed_group(&drag);
            self.cards_drag_destination = None;
        }
    }

    /// Restore disclosure scopes collapsed for a drag. Runs on commit and
    /// cancel so a dragged group returns to exactly its pre-drag expanded
    /// state at its new location. Each scope restores independently: a group
    /// expanded only in the Overview must not gain Explorer expansion as a
    /// side effect (and vice versa).
    fn restore_drag_collapsed_group(&mut self, drag: &HierarchyPointerDrag) {
        if let Some(id) = drag.collapsed_cards_group.as_deref()
            && self.explorer.nodes.contains_key(id)
        {
            self.cards_expanded.insert(id.to_owned());
            self.cards_grid_cache.get_mut().take();
            self.cards_word_counts_cache.get_mut().take();
        }
        if let Some(id) = drag.collapsed_explorer_group.as_deref()
            && self.explorer.nodes.contains_key(id)
        {
            self.explorer.expanded.insert(id.to_owned());
        }
    }

    fn restore_drag_selection(&mut self, drag: &HierarchyPointerDrag) {
        self.explorer.selected = drag
            .selected_before
            .iter()
            .filter(|id| self.explorer.nodes.contains_key(*id))
            .cloned()
            .collect();
        self.explorer.selection_anchor = drag
            .anchor_before
            .as_ref()
            .filter(|id| self.explorer.nodes.contains_key(*id))
            .cloned();
        self.sync_selection_context();
    }

    pub(crate) fn preview_destination(
        &self,
        id: &str,
        destination: DragDestination,
    ) -> Option<DragDestination> {
        let drag = self.pointer_drag.as_ref()?;
        if self.dragged_subtree_contains(id) {
            return Some(DragDestination::BeforeSibling(drag.source_id.clone()));
        }
        self.explorer
            .normalized_selected_ids()
            .iter()
            .all(|source| {
                self.explorer.drag_validity(source, destination.clone()) == DragValidity::Allowed
            })
            .then_some(destination)
    }

    fn projected_drop(&self, destination: &DragDestination) -> Option<ExplorerState> {
        if self.pointer_drag.as_ref().is_some_and(|drag| {
            *destination == DragDestination::BeforeSibling(drag.source_id.clone())
        }) {
            let mut preview = self.explorer.clone();
            preview.expanded = self.cards_expanded.clone();
            return Some(preview);
        }
        let moving = self
            .explorer
            .normalized_selected_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if moving.is_empty()
            || moving.iter().any(|source| {
                self.explorer.drag_validity(source, destination.clone()) != DragValidity::Allowed
            })
        {
            return None;
        }
        let parent = match destination {
            DragDestination::IntoGroup(id) => id.clone(),
            DragDestination::BeforeSibling(id) | DragDestination::AfterSibling(id) => {
                self.explorer.nodes.get(id)?.parent.clone()?
            }
            DragDestination::EditorPane(_) => return None,
        };
        let mut preview = self.explorer.clone();
        preview.expanded = self.cards_expanded.clone();
        for id in &moving {
            let old_parent = preview.nodes[id].parent.clone()?;
            preview
                .nodes
                .get_mut(&old_parent)?
                .children
                .retain(|child| child != id);
        }
        let siblings = &mut preview.nodes.get_mut(&parent)?.children;
        let index = match destination {
            DragDestination::BeforeSibling(id) => siblings.iter().position(|child| child == id)?,
            DragDestination::AfterSibling(id) => siblings.iter().position(|child| child == id)? + 1,
            _ => siblings.len(),
        };
        siblings.splice(index..index, moving.iter().cloned());
        let section = preview.nodes[&parent].section_id.clone();
        for id in &moving {
            preview.nodes.get_mut(id)?.parent = Some(parent.clone());
            let mut descendants = vec![id.clone()];
            while let Some(id) = descendants.pop() {
                let node = preview.nodes.get_mut(&id)?;
                node.section_id = section.clone();
                descendants.extend(node.children.iter().cloned());
            }
        }
        preview.expanded.insert(parent);
        Some(preview)
    }

    /// While a card has no drop target, its source is in flight rather than
    /// occupying a hidden slot. Keep the nodes for the floating card, but
    /// remove the moving roots from their parents' visible child lists.
    fn projected_card_vacancy(&self) -> Option<ExplorerState> {
        let mut preview = self.explorer.clone();
        preview.expanded = self.cards_expanded.clone();
        let moving = self.explorer.normalized_selected_ids();
        if moving.is_empty() {
            return None;
        }
        for id in moving {
            let parent = preview.nodes.get(id)?.parent.clone()?;
            preview
                .nodes
                .get_mut(&parent)?
                .children
                .retain(|child| child != id);
        }
        Some(preview)
    }

    fn preview_changes_hierarchy(&self, preview: &ExplorerState) -> bool {
        self.explorer.nodes.iter().any(|(id, node)| {
            preview.nodes.get(id).is_none_or(|projected| {
                projected.parent != node.parent
                    || projected.children != node.children
                    || projected.section_id != node.section_id
            })
        })
    }

    pub fn explorer(&self) -> &ExplorerState {
        &self.explorer
    }

    pub(crate) const fn explorer_scroll_offset(&self) -> f32 {
        self.explorer_scroll_offset
    }

    pub(crate) const fn explorer_viewport_height(&self, initial_upper_bound: f32) -> f32 {
        if self.explorer_viewport_measured {
            self.explorer_viewport_height
        } else {
            initial_upper_bound.max(self.explorer_viewport_height)
        }
    }

    pub fn tree_clipboard_kind(&self) -> Option<TreeClipboardKind> {
        self.tree_clipboard
            .as_ref()
            .filter(|clipboard| clipboard.session == self.session)
            .map(|clipboard| clipboard.kind)
    }

    pub fn can_copy_or_cut_selection(&self) -> bool {
        let selected = self.explorer.normalized_selected_ids();
        !selected.is_empty()
            && selected.iter().all(|id| {
                self.explorer
                    .nodes
                    .get(*id)
                    .is_some_and(|node| node.kind != HierarchyNodeKind::Root)
            })
    }

    /// Resolves the ordinary Explorer paste destination from the current
    /// selection: containers receive children and a document receives pasted
    /// siblings immediately after it.
    pub fn clipboard_paste_destination(&self) -> Option<DragDestination> {
        let node_id = self.explorer.selected_ids().into_iter().next()?;
        let row = self.explorer.row(node_id)?;
        Some(match row.kind {
            HierarchyRowKind::Root | HierarchyRowKind::Group => {
                DragDestination::IntoGroup(node_id.to_owned())
            }
            HierarchyRowKind::Document => DragDestination::AfterSibling(node_id.to_owned()),
        })
    }

    pub(crate) fn cards_disclosure(&self, id: &str) -> Option<crate::motion::Disclosure> {
        self.cards_disclosures.get(id).cloned()
    }

    pub(crate) fn cards_disclosures_mounted(&self) -> bool {
        !self.cards_disclosures.is_empty()
    }

    pub fn hierarchy_drag_source(&self) -> Option<&str> {
        self.pointer_drag
            .as_ref()
            .map(|drag| drag.source_id.as_str())
    }

    pub fn hierarchy_drag_destination(&self) -> Option<&DragDestination> {
        self.pointer_drag
            .as_ref()
            .and_then(|drag| drag.destination.as_ref())
    }

    pub(crate) fn has_context_menu(&self) -> bool {
        self.hierarchy_context_menu.is_some()
            || self.tab_context.is_some()
            || self.comment_context.is_some()
    }

    pub(crate) fn tab_context(&self) -> Option<&(crate::EditorPane, String, Point)> {
        self.tab_context.as_ref()
    }

    pub fn hierarchy_context_menu(&self) -> Option<&str> {
        self.hierarchy_context_menu.as_deref()
    }

    pub const fn hierarchy_context_point(&self) -> Point {
        self.hierarchy_context_point
    }

    /// The Explorer-local creation menu follows the current structure context:
    /// a selected container, the selected document's parent, or Manuscript.
    pub fn explorer_creation_parent_id(&self) -> Option<&str> {
        if let Some(selected) = self.explorer.selected_ids().into_iter().next()
            && let Some(row) = self.explorer.row(selected)
        {
            return match row.kind {
                HierarchyRowKind::Root | HierarchyRowKind::Group => Some(row.id),
                HierarchyRowKind::Document => row.parent_id,
            };
        }
        let manuscript = stable_id_string(ProjectSection::Manuscript.root_id().as_bytes());
        self.explorer
            .row(&manuscript)
            .map(|row| row.id)
            .or_else(|| self.explorer.root_ids().into_iter().next())
    }

    pub(crate) fn outline_creation_parent_id(&self) -> Option<&str> {
        self.outline_field
            .as_ref()
            .and_then(|(id, _)| self.explorer.row(id))
            .and_then(|row| {
                if row.kind == HierarchyRowKind::Group {
                    Some(row.id)
                } else {
                    row.parent_id
                }
            })
            .or_else(|| self.explorer_creation_parent_id())
    }

    pub(crate) fn renaming_created_item(&self) -> bool {
        self.hierarchy_rename.as_ref().is_some_and(|rename| {
            self.open_created_after_rename.as_deref() == Some(rename.node_id.as_str())
        })
    }

    pub fn hierarchy_rename(&self) -> Option<(&str, &str)> {
        self.hierarchy_rename
            .as_ref()
            .map(|rename| (rename.node_id.as_str(), rename.title.as_str()))
    }

    /// Clears a cut payload only after the runtime reports a durable move and
    /// refreshed authoritative snapshot. Copy payloads remain reusable.
    pub fn complete_tree_paste(&mut self, kind: TreeClipboardKind) {
        if kind == TreeClipboardKind::Cut {
            self.explorer.complete_cut();
            self.tree_clipboard = None;
        }
    }

    pub fn select_tree_roots(&mut self, node_ids: &[String]) {
        self.explorer.selected = node_ids
            .iter()
            .filter(|node_id| {
                self.explorer
                    .nodes
                    .get(*node_id)
                    .is_some_and(|node| node.kind != HierarchyNodeKind::Root)
            })
            .cloned()
            .collect();
        self.explorer.selection_anchor = node_ids.last().cloned();
        self.explorer.normalize_selection();
    }

    pub(crate) fn reveal_card(&mut self, node_id: &str, width: f32) -> Option<f32> {
        let cards = self.cards();
        let index = cards
            .explorer
            .preorder_ids()
            .into_iter()
            .filter(|id| cards.is_visible_item(id))
            .position(|id| id == node_id)?;
        let columns = crate::cards_layout::column_count(width);
        let offset = cards
            .grid_rows(columns, width)
            .iter()
            .take_while(|row| row.end <= index)
            .map(|row| row.height)
            .sum();
        self.cards_scroll_offset = offset;
        Some(offset)
    }

    pub(crate) fn outline_word_counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::<String, usize>::new();
        let explorer = self.displayed_explorer();
        for id in explorer.preorder_ids().into_iter().rev() {
            let node = &explorer.nodes[id];
            let words = node
                .document_id
                .as_deref()
                .and_then(|document| self.editor.document_word_count(document))
                .unwrap_or_else(|| counts.get(id).copied().unwrap_or_default());
            counts.insert(id.to_owned(), words);
            if let Some(parent) = &node.parent {
                *counts.entry(parent.clone()).or_default() += words;
            }
        }
        counts
    }

    fn cards_word_counts(&self) -> Rc<BTreeMap<String, usize>> {
        if let Some(counts) = self.cards_word_counts_cache.borrow().as_ref() {
            return Rc::clone(counts);
        }
        let counts = Rc::new(self.outline_word_counts());
        *self.cards_word_counts_cache.borrow_mut() = Some(Rc::clone(&counts));
        counts
    }

    pub(crate) fn selected_outline_words(&self) -> usize {
        let counts = self.outline_word_counts();
        self.explorer
            .normalized_selected_ids()
            .into_iter()
            .filter_map(|id| counts.get(id))
            .sum()
    }

    pub fn cards(&self) -> CardsState<'_> {
        let labels = self
            .settings
            .metadata_order
            .iter()
            .filter_map(|id| self.settings.metadata_definitions.get(id))
            .map(|field| field.label.as_str())
            .collect();
        CardsState {
            details_expanded: &self.card_details_expanded,
            disclosures: &self.cards_disclosures,
            explorer: self.displayed_explorer(),
            expanded: self
                .pointer_drag
                .as_ref()
                .and_then(|drag| drag.preview.as_ref())
                .or(self.drop_preview.as_ref())
                .map(|preview| &preview.expanded)
                .unwrap_or(&self.cards_expanded),
            section_id: &self.cards_section,
            word_counts: self.cards_word_counts(),
            scroll_offset: self.cards_scroll_offset,
            measurements: &self.cards_measurements,
            grid_cache: &self.cards_grid_cache,
            drag_destination: self.cards_drag_destination.as_ref(),
            last_activated_document: self.last_activated_document.as_deref(),
            visible_metadata_labels: labels,
            definitions: &self.settings.metadata_definitions,
            field_order: &self.settings.metadata_order,
            values: &self.metadata_values,
        }
    }

    pub fn explorer_active_panes(&self, node_id: &str) -> (bool, bool) {
        let Some(document_id) = self
            .explorer
            .nodes
            .get(node_id)
            .and_then(|node| node.document_id.as_deref())
        else {
            return (false, false);
        };
        (
            self.editor.pane(EditorPane::Primary).active_document() == Some(document_id),
            self.editor.pane(EditorPane::Companion).active_document() == Some(document_id),
        )
    }

    pub fn inspector(&self) -> InspectorState<'_> {
        InspectorState {
            explorer: &self.explorer,
            definitions: &self.settings.metadata_definitions,
            field_order: &self.settings.metadata_order,
            values: &self.metadata_values,
        }
    }

    pub(crate) fn metadata_editor(&self, node: &str, field: &str) -> Option<&text_editor::Content> {
        self.metadata_editors
            .get(&(node.to_owned(), field.to_owned()))
    }

    fn sync_metadata_editors(&mut self) {
        let Some(node) = self
            .outline_field
            .as_ref()
            .map(|(node, _)| node.clone())
            .or_else(|| {
                self.explorer
                    .selected_ids()
                    .first()
                    .map(|id| (*id).to_owned())
            })
        else {
            self.metadata_editors.clear();
            return;
        };
        // Only the selected card (or an active inline edit) needs live editor
        // state. Committed and pending values live in separate maps.
        self.metadata_editors.retain(|(id, field), _| {
            id == &node && self.settings.metadata_definitions.contains_key(field)
        });
        let fields = self
            .inspector()
            .metadata_items(&node)
            .into_iter()
            .map(|item| {
                (
                    item.field_id.to_owned(),
                    item.effective_value.unwrap_or_default().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        for (field, value) in fields {
            let editor = self
                .metadata_editors
                .entry((node.clone(), field))
                .or_default();
            if editor.text() != value {
                *editor = text_editor::Content::with_text(&value);
            }
        }
    }

    pub(crate) fn synopsis_editor(&self, node_id: &str) -> Option<&text_editor::Content> {
        self.synopsis_editors.get(node_id)
    }

    fn ensure_synopsis_editor(&mut self, node_id: &str) -> Option<&mut text_editor::Content> {
        let synopsis = &self.explorer.nodes.get(node_id)?.synopsis;
        Some(
            self.synopsis_editors
                .entry(node_id.to_owned())
                .or_insert_with(|| text_editor::Content::with_text(synopsis)),
        )
    }

    fn replace_synopsis_editor(&mut self, node_id: &str, synopsis: &str) {
        if let Some(editor) = self.synopsis_editors.get_mut(node_id) {
            *editor = text_editor::Content::with_text(synopsis);
        }
    }

    /// Reconciles canonical synopsis text without replacing an editor whose
    /// text already matches. `text_editor::Content` owns the selection and
    /// cursor, so recreating it after an acknowledged edit moves the caret
    /// back to the start and reverses subsequent English typing.
    fn reconcile_synopsis_editors(&mut self) {
        self.synopsis_editors
            .retain(|node_id, _| self.explorer.nodes.contains_key(node_id));
        self.synopsis_drafts.retain(|node_id, draft| {
            self.explorer
                .nodes
                .get(node_id)
                .is_some_and(|node| draft != &node.synopsis)
        });
        for (node_id, editor) in &mut self.synopsis_editors {
            if self.synopsis_drafts.contains_key(node_id) {
                continue;
            }
            let synopsis = &self.explorer.nodes[node_id].synopsis;
            if editor.text() != *synopsis {
                *editor = text_editor::Content::with_text(synopsis);
            }
        }
    }

    /// The Inspector follows the most recently focused editor or Explorer row.
    /// Explorer selection is also the deterministic fallback when neither has
    /// an applicable context.
    pub fn inspector_node_id(&self) -> Option<&str> {
        match self.editor.inspector_context() {
            InspectorContext::Document { document_id } => {
                self.explorer.node_id_for_document(document_id)
            }
            InspectorContext::Group { group_id } => Some(group_id.as_str()),
            InspectorContext::None => None,
        }
        .or_else(|| self.explorer.selected_ids().into_iter().next())
    }

    pub fn settings(&self) -> &SettingsState {
        &self.settings
    }

    pub const fn assistant_tab(&self) -> AssistantDockTab {
        self.assistant_tab
    }

    pub(crate) const fn last_assistant_tab(&self) -> AssistantDockTab {
        self.last_assistant_tab
    }

    pub(crate) fn clear_plan_pause_errors(&mut self) {
        let limit = parchmint_assistant_api::AssistantError::PlanUsageLimitReached.to_string();
        for thread in self.assistant_threads.values_mut().chain(
            self.assistant_archived_threads
                .values_mut()
                .map(|(_, thread)| thread),
        ) {
            if thread
                .error
                .as_ref()
                .is_some_and(|error| error.contains(&limit))
            {
                thread.error = None;
            }
        }
    }

    pub(crate) fn cancel_chatgpt_sign_in(&self) {
        if let Some(cancelled) = &self.assistant_settings.plan_cancel {
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn assistant_settings(&self) -> &AssistantSettingsState {
        &self.assistant_settings
    }

    pub(crate) fn assistant_settings_mut(&mut self) -> &mut AssistantSettingsState {
        &mut self.assistant_settings
    }

    pub(crate) fn assistant_thread(&self, _tab: AssistantDockTab) -> Option<&AssistantThread> {
        self.assistant_threads.get(&AssistantDockTab::Ask)
    }

    /// The unfinished @ token at the caret; offsets are UTF-8 byte boundaries.
    pub(crate) fn assistant_reference_query(&self) -> Option<(std::ops::Range<usize>, String)> {
        let thread = self.assistant_thread(self.assistant_tab)?;
        if thread.reference_dismissed {
            return None;
        }
        let cursor = thread.draft_editor.cursor();
        if cursor.selection.is_some() {
            return None;
        }
        let line = thread.draft.split('\n').nth(cursor.position.line)?;
        let column = cursor.position.column.min(line.len());
        let prefix = line.get(..column)?;
        let start = prefix.rfind('@')?;
        if start > 0 && !prefix[..start].ends_with(char::is_whitespace) {
            return None;
        }
        let query = &prefix[start + 1..];
        if query.len() > 100 || query.contains(['@', '\n']) {
            return None;
        }
        let offset = thread
            .draft
            .split_inclusive('\n')
            .take(cursor.position.line)
            .map(str::len)
            .sum::<usize>();
        Some((offset + start..offset + column, query.to_lowercase()))
    }

    pub(crate) fn assistant_reference_choices(&self) -> Vec<(String, String, bool)> {
        let Some((_, query)) = self.assistant_reference_query() else {
            return Vec::new();
        };
        self.explorer
            .nodes
            .values()
            .filter(|node| {
                node.kind != HierarchyNodeKind::Root && node.title.to_lowercase().contains(&query)
            })
            .filter(|node| self.explorer.title(&node.section_id) != Some("Unfiled"))
            .take(8)
            .map(|node| {
                let section = self.explorer.title(&node.section_id).unwrap_or("");
                let parent = node
                    .parent
                    .as_deref()
                    .filter(|id| *id != node.section_id)
                    .and_then(|id| self.explorer.title(id));
                let label = parent.map_or_else(
                    || format!("{} · {section}", node.title),
                    |parent| format!("{} · {section} / {parent}", node.title),
                );
                (
                    node.id.clone(),
                    label,
                    node.kind == HierarchyNodeKind::Group,
                )
            })
            .collect()
    }

    pub(crate) fn assistant_return(&self) -> Option<&AssistantReturnLocation> {
        self.assistant_return.as_ref()
    }

    pub(crate) fn remember_assistant_return(&mut self, location: AssistantReturnLocation) {
        if self.assistant_return.is_none() {
            self.assistant_return = Some(location);
        }
    }

    pub(crate) fn clear_assistant_return(&mut self) {
        self.assistant_return = None;
    }

    pub(crate) fn prune_assistant_return(&mut self) {
        if self.assistant_return.as_ref().is_some_and(|location| {
            !self
                .editor
                .pane(EditorPane::Primary)
                .tabs()
                .iter()
                .any(|tab| tab.id() == location.tab_id())
        }) {
            self.assistant_return = None;
        }
    }

    pub(crate) fn remap_assistant_return_for_promotion(&mut self, scratch: &str, document: &str) {
        if let Some(AssistantReturnLocation::Scratch { tab_id }) = self.assistant_return.as_mut()
            && tab_id == scratch
        {
            *tab_id = document.to_owned();
        }
    }

    pub(crate) fn upgrade_assistant_scratch_return(&mut self, location: AssistantReturnLocation) {
        if matches!(self.assistant_return.as_ref(), Some(AssistantReturnLocation::Scratch { tab_id }) if tab_id == location.tab_id())
        {
            self.assistant_return = Some(location);
        }
    }

    pub(crate) fn assistant_thread_mut(&mut self, _tab: AssistantDockTab) -> &mut AssistantThread {
        match self.assistant_threads.entry(AssistantDockTab::Ask) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(AssistantThread {
                mode: _tab,
                ..AssistantThread::new()
            }),
        }
    }

    pub(crate) fn assistant_thread_by_id_mut(
        &mut self,
        _tab: AssistantDockTab,
        id: &str,
    ) -> Option<&mut AssistantThread> {
        if self
            .assistant_threads
            .get(&AssistantDockTab::Ask)
            .is_some_and(|thread| thread.id == id)
        {
            return self.assistant_threads.get_mut(&AssistantDockTab::Ask);
        }
        self.assistant_archived_threads
            .get_mut(id)
            .map(|(_, thread)| thread)
    }

    pub(crate) fn assistant_thread_by_id(
        &self,
        _tab: AssistantDockTab,
        id: &str,
    ) -> Option<&AssistantThread> {
        self.assistant_threads
            .get(&AssistantDockTab::Ask)
            .filter(|thread| thread.id == id)
            .or_else(|| {
                self.assistant_archived_threads
                    .get(id)
                    .map(|(_, thread)| thread)
            })
    }

    pub(crate) fn check_edit_is_current(
        &self,
        conversation_id: &str,
        origin: &AssistantEditOrigin,
    ) -> bool {
        let Some(thread) = self.assistant_thread_by_id(AssistantDockTab::Check, conversation_id)
        else {
            return false;
        };
        let Some(report) = thread
            .turns
            .get(origin.turn)
            .and_then(|turn| turn.result.check_report.as_ref())
        else {
            return false;
        };
        if report.scope.as_ref() != Some(&origin.scope)
            || report.findings.get(origin.finding) != Some(&origin.finding_snapshot)
            || thread.context_scope != origin.scope.evidence_scope
            || thread.selection_only != origin.scope.selection_only
            || thread.excluded_context != origin.scope.excluded.iter().cloned().collect()
            || origin
                .finding_snapshot
                .evidence
                .iter()
                .any(|source| !self.assistant_source_is_current(source))
        {
            return false;
        }
        let within = |node: &str, root: &str| node == root || self.explorer.is_ancestor(root, node);
        if self.explorer.title(&origin.scope.target).is_none()
            || origin
                .scope
                .evidence_scope
                .as_ref()
                .is_some_and(|root| self.explorer.title(root).is_none())
            || origin
                .scope
                .excluded
                .iter()
                .any(|root| self.explorer.title(root).is_none())
            || origin.finding_snapshot.evidence.iter().any(|source| {
                let Some(node) = self.node_for_document(&source.document_id) else {
                    return true;
                };
                origin.scope.excluded.iter().any(|root| within(&node, root))
                    || (origin.scope.selection_only && !within(&node, &origin.scope.target))
                    || origin.scope.evidence_scope.as_ref().is_some_and(|root| {
                        !within(&node, &origin.scope.target) && !within(&node, root)
                    })
            })
        {
            return false;
        }
        let Some(source) = origin.finding_snapshot.evidence.get(origin.evidence) else {
            return false;
        };
        if source.original.is_some()
            || source.section == parchmint_assistant_api::ProjectSection::Notes
            || source.anchor.is_none()
        {
            return false;
        }
        let Some(node) = self.node_for_document(&source.document_id) else {
            return false;
        };
        within(&node, &origin.scope.target)
    }

    pub(crate) fn check_edit_origin(
        &self,
        conversation_id: &str,
        turn: usize,
        finding: usize,
        evidence: usize,
    ) -> Option<AssistantEditOrigin> {
        let thread = self.assistant_threads.get(&AssistantDockTab::Ask)?;
        if thread.id != conversation_id {
            return None;
        }
        let report = thread.turns.get(turn)?.result.check_report.as_ref()?;
        let origin = AssistantEditOrigin {
            turn,
            finding,
            evidence,
            scope: report.scope.clone()?,
            finding_snapshot: report.findings.get(finding)?.clone(),
            session: None,
        };
        let source = origin.finding_snapshot.evidence.get(evidence)?;
        (self.check_edit_is_current(conversation_id, &origin)
            && self.editor.pane(EditorPane::Primary).active_document()
                == Some(source.document_id.as_str()))
        .then_some(origin)
    }

    /// Capture a decision only from the active conversation's validated,
    /// still-current findings. Notes lack stable note identities here and are
    /// intentionally not eligible for durable decisions.
    pub(crate) fn check_decision_candidate(
        &self,
        conversation_id: &str,
        turn: usize,
        finding: usize,
        decision: parchmint_domain::ContinuityDecision,
    ) -> Option<parchmint_domain::ContinuityDecisionRecord> {
        self.build_check_decision(conversation_id, turn, finding, decision, true)
    }

    fn build_check_decision(
        &self,
        conversation_id: &str,
        turn: usize,
        finding: usize,
        decision: parchmint_domain::ContinuityDecision,
        require_current: bool,
    ) -> Option<parchmint_domain::ContinuityDecisionRecord> {
        use parchmint_domain::{CheckDecisionId, ContinuityCategory};
        let thread = self.assistant_threads.get(&AssistantDockTab::Ask)?;
        if thread.id != conversation_id {
            return None;
        }
        let result = &thread.turns.get(turn)?.result;
        let report = result.check_report.as_ref()?;
        let scope = report.scope.as_ref()?;
        let finding = report.findings.get(finding)?;
        if require_current
            && finding
                .evidence
                .iter()
                .any(|item| !self.assistant_source_is_current(item))
        {
            return None;
        }
        let within = |node: &str, root: &str| node == root || self.explorer.is_ancestor(root, node);
        if require_current {
            let nodes = [
                self.node_for_document(&finding.evidence[0].document_id)?,
                self.node_for_document(&finding.evidence[1].document_id)?,
            ];
            if !nodes.iter().any(|node| within(node, &scope.target))
                || nodes
                    .iter()
                    .any(|node| scope.excluded.iter().any(|excluded| within(node, excluded)))
                || scope.evidence_scope.as_ref().is_some_and(|root| {
                    nodes
                        .iter()
                        .any(|node| !within(node, &scope.target) && !within(node, root))
                })
            {
                return None;
            }
        }
        let mut record = parchmint_assistant_core::continuity_match::capture(
            finding,
            scope,
            &result.context,
            decision,
        )?;
        let mut identity = b"parchmint-check-decision-v1".to_vec();
        let mut add = |value: &[u8]| {
            identity.extend_from_slice(&(value.len() as u64).to_be_bytes());
            identity.extend_from_slice(value);
        };
        let category_tag = match record.category {
            ContinuityCategory::IdentityAppearance => "identity-appearance",
            ContinuityCategory::TimeTravel => "time-travel",
            ContinuityCategory::ObjectsPossession => "objects-possession",
            ContinuityCategory::Rules => "rules",
            ContinuityCategory::Relationships => "relationships",
            ContinuityCategory::Knowledge => "knowledge",
            ContinuityCategory::Other => "other",
        };
        add(category_tag.as_bytes());
        add(record.explanation.as_bytes());
        add(record.target.as_bytes());
        for evidence in &record.evidence {
            add(evidence.document.as_bytes());
            add(&evidence.revision.to_be_bytes());
            add(evidence.quote.as_bytes());
            add(evidence.before.as_bytes());
            add(evidence.after.as_bytes());
            if let Some(original) = &evidence.original {
                add(original.source_id.as_bytes());
                add(&original.sha256);
            } else {
                add(&[]);
            }
        }
        if let Some(scope) = record.evidence_scope {
            add(scope.as_bytes());
        } else {
            add(&[]);
        }
        for excluded in &record.excluded {
            add(excluded.as_bytes());
        }
        add(&[u8::from(record.selection_only)]);
        let hash = parchmint_project_format::ContentHash::of_bytes(&identity);
        let mut id = [0; 16];
        id.copy_from_slice(&hash.as_bytes()[..16]);
        record.id = if let Some(matched) = &finding.matched_decision_id {
            let matched = CheckDecisionId::from_bytes(parchmint_domain::decode_stable_id(matched)?);
            let existing = self.continuity_decisions.get(&matched)?;
            if !existing.same_issue_as(&record) {
                return None;
            }
            matched
        } else {
            CheckDecisionId::from_bytes(id)
        };
        record.validate().ok()?;
        if let Some(existing) = self.continuity_decisions.get(&record.id) {
            if !existing.same_issue_as(&record) {
                return None;
            }
            record.rationale.clone_from(&existing.rationale);
        }
        Some(record)
    }

    pub(crate) fn assistant_conversation(&self, id: &str) -> Option<&AssistantThread> {
        self.assistant_threads
            .get(&AssistantDockTab::Ask)
            .filter(|thread| thread.id == id)
            .or_else(|| {
                self.assistant_archived_threads
                    .get(id)
                    .map(|(_, thread)| thread)
            })
    }

    pub(crate) fn assistant_conversation_choices(
        &self,
        _tab: AssistantDockTab,
    ) -> Vec<AssistantConversationChoice> {
        let active = self
            .assistant_threads
            .get(&AssistantDockTab::Ask)
            .map(|thread| thread.id.as_str());
        let mut choices = self
            .assistant_threads
            .get(&AssistantDockTab::Ask)
            .into_iter()
            .chain(
                self.assistant_archived_threads
                    .values()
                    .map(|(_, thread)| thread),
            )
            .map(|thread| {
                let preview = if !thread.draft.trim().is_empty() {
                    format!("Draft: {}", thread.draft.trim())
                } else if let Some(pending) = &thread.pending {
                    pending.prompt.clone()
                } else if let Some(turn) = thread.turns.last() {
                    turn.question.clone()
                } else {
                    String::new()
                };
                AssistantConversationChoice {
                    id: thread.id.clone(),
                    label: thread.title.clone(),
                    preview: preview
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(100)
                        .collect(),
                    pending: thread.pending.is_some(),
                }
            })
            .collect::<Vec<_>>();
        choices.sort_by(|left, right| {
            (Some(right.id.as_str()) == active)
                .cmp(&(Some(left.id.as_str()) == active))
                .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
                .then_with(|| left.id.cmp(&right.id))
        });
        choices
    }

    /// Escape dismisses row editing before leaving the full Conversations view.
    /// Returns whether the list remains open; None means this view was not open.
    pub(crate) fn dismiss_assistant_conversations(&mut self) -> Option<bool> {
        if !self
            .assistant_thread(self.assistant_tab)
            .is_some_and(|thread| thread.list_open)
        {
            return None;
        }
        let has_action = self
            .assistant_thread(self.assistant_tab)
            .is_some_and(|thread| thread.conversation_menu.is_some())
            || self
                .assistant_conversation_choices(self.assistant_tab)
                .iter()
                .any(|choice| {
                    self.assistant_conversation(&choice.id)
                        .is_some_and(|thread| thread.renaming || thread.confirming_delete)
                });
        if has_action {
            for thread in self.assistant_threads.values_mut().chain(
                self.assistant_archived_threads
                    .values_mut()
                    .map(|(_, thread)| thread),
            ) {
                thread.renaming = false;
                thread.confirming_delete = false;
            }
            self.assistant_thread_mut(self.assistant_tab)
                .conversation_menu = None;
            Some(true)
        } else {
            self.assistant_thread_mut(self.assistant_tab).list_open = false;
            Some(false)
        }
    }

    pub(crate) fn assistant_conversation_search_results(&self) -> Vec<AssistantConversationChoice> {
        let query = self
            .assistant_thread(self.assistant_tab())
            .map(|thread| thread.conversation_search.trim().to_lowercase())
            .unwrap_or_default();
        self.assistant_conversation_choices(self.assistant_tab())
            .into_iter()
            .filter(|choice| {
                query.is_empty()
                    || choice.label.to_lowercase().contains(&query)
                    || choice.preview.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub(crate) fn update_assistant_auto_title(
        &mut self,
        id: &str,
        prompt: &str,
        answer: &str,
        context_title: Option<&str>,
    ) {
        if !self
            .assistant_conversation(id)
            .is_some_and(|thread| thread.auto_title && thread.turns.is_empty())
        {
            return;
        }
        let base = assistant_topic_title(prompt, answer, context_title);
        let existing = self
            .assistant_conversation_choices(AssistantDockTab::Ask)
            .into_iter()
            .filter(|choice| choice.id != id)
            .map(|choice| choice.label)
            .collect::<BTreeSet<_>>();
        let mut title = base.clone();
        let mut suffix = 2;
        while existing.contains(&title) {
            title = format!("{base} ({suffix})");
            suffix += 1;
        }
        if let Some(thread) = self.assistant_thread_by_id_mut(AssistantDockTab::Ask, id) {
            thread.title = title;
        }
    }

    pub(crate) fn assistant_history_error(&self) -> Option<&str> {
        self.assistant_history_error.as_deref()
    }

    pub(crate) fn set_assistant_history_error(&mut self, error: Option<String>) {
        self.assistant_history_error = error;
    }

    pub(crate) fn mark_assistant_history_touched(&mut self) {
        self.assistant_history_touched = true;
    }

    pub(crate) fn assistant_history_touched(&self) -> bool {
        self.assistant_history_touched
    }

    pub(crate) fn assistant_history_check_pending(&self) -> bool {
        self.assistant_history_check_pending
    }

    pub(crate) fn set_assistant_history_check_pending(&mut self, pending: bool) {
        self.assistant_history_check_pending = pending;
    }

    pub(crate) fn accept_assistant_history_status(&mut self, status: Result<bool, String>) {
        match status {
            Ok(true) => {}
            Ok(false) => {
                self.assistant_history_check_pending = false;
                self.assistant_history_error = None;
            }
            Err(error) => {
                self.assistant_history_check_pending = false;
                self.assistant_history_error = Some(error);
            }
        }
    }

    pub(crate) fn assistant_conversation_snapshot(
        &self,
    ) -> parchmint_ui_api::AssistantConversationState {
        use parchmint_assistant_api::AssistantMode;
        let threads =
            self.assistant_threads
                .values()
                .map(|thread| (thread.mode, thread, true))
                .chain(
                    self.assistant_archived_threads
                        .values()
                        .map(|(_, thread)| (thread.mode, thread, false)),
                )
                .filter_map(|(tab, thread, active)| {
                    let mode = match tab {
                        AssistantDockTab::Ask => AssistantMode::Ask,
                        AssistantDockTab::Check => AssistantMode::Check,
                        AssistantDockTab::Research => AssistantMode::Research,
                        AssistantDockTab::Notes => return None,
                    };
                    let mut interrupted_prompts = thread.interrupted_prompts.clone();
                    let mut interrupted_modes: Vec<_> = (0..interrupted_prompts.len())
                        .map(|i| {
                            thread
                                .interrupted_modes
                                .get(i)
                                .copied()
                                .unwrap_or(thread.mode)
                        })
                        .collect();
                    if let Some(pending) = &thread.pending
                        && !interrupted_prompts.iter().zip(&interrupted_modes).any(
                            |(prompt, mode)| prompt == &pending.prompt && *mode == pending.mode,
                        )
                    {
                        interrupted_prompts.push(pending.prompt.clone());
                        interrupted_modes.push(pending.mode);
                    }
                    Some(parchmint_ui_api::AssistantSavedThread {
                        mode,
                        id: thread.id.clone(),
                        title: thread.title.clone(),
                        auto_title: thread.auto_title,
                        active,
                        research_import: thread.research_import.as_ref().map(save_research_import),
                        draft: thread.draft.clone(),
                        prompt_history: thread.prompt_history.clone(),
                        turns: thread
                            .turns
                            .iter()
                            .map(|turn| parchmint_ui_api::AssistantSavedTurn {
                                mode: Some(turn.mode.request_mode()),
                                question: turn.question.clone(),
                                result: turn.result.clone(),
                            })
                            .collect(),
                        note_proposal: thread.note_proposal.clone(),
                        interrupted_prompts,
                        interrupted_modes: interrupted_modes
                            .into_iter()
                            .map(AssistantDockTab::request_mode)
                            .collect(),
                        pinned_context: thread.pinned_context.iter().cloned().collect(),
                        excluded_context: thread.excluded_context.iter().cloned().collect(),
                        context_scope: thread.context_scope.clone(),
                        selection_only: thread.selection_only,
                    })
                })
                .collect();
        parchmint_ui_api::AssistantConversationState {
            threads,
            research_import: None,
        }
    }

    pub(crate) fn restore_assistant_conversations(
        &mut self,
        snapshot: parchmint_ui_api::AssistantConversationState,
    ) -> Result<(), String> {
        use parchmint_assistant_api::AssistantMode;
        let mut restored: BTreeMap<AssistantDockTab, AssistantThread> = BTreeMap::new();
        let mut archived = BTreeMap::new();
        let mut ids = BTreeSet::new();
        let mut active_selected = false;
        // Preserve manual names exactly and reserve them before refining any
        // automatically named history, regardless of saved ordering.
        let mut titles = snapshot
            .threads
            .iter()
            .filter(|saved| !saved.auto_title || saved.turns.is_empty())
            .map(|saved| {
                if saved.title.trim().is_empty() {
                    "New conversation".to_owned()
                } else {
                    saved.title.clone()
                }
            })
            .collect::<BTreeSet<_>>();
        let mut automatic = snapshot
            .threads
            .iter()
            .enumerate()
            .filter(|(_, saved)| saved.auto_title && !saved.turns.is_empty())
            .collect::<Vec<_>>();
        automatic.sort_by(|(left_index, left), (right_index, right)| {
            left.id
                .cmp(&right.id)
                .then_with(|| left_index.cmp(right_index))
        });
        let mut refined_titles = BTreeMap::new();
        for (index, saved) in automatic {
            let first = &saved.turns[0];
            let context_title = first
                .result
                .context
                .iter()
                .find(|source| source.section != parchmint_assistant_api::ProjectSection::Notes)
                .map(|source| source.title.as_str());
            let base =
                assistant_topic_title(&first.question, &first.result.response.text, context_title);
            let mut title = base.clone();
            let mut suffix = 2;
            while titles.contains(&title) {
                title = format!("{base} ({suffix})");
                suffix += 1;
            }
            titles.insert(title.clone());
            refined_titles.insert(index, title);
        }
        for (index, saved) in snapshot.threads.into_iter().enumerate() {
            let tab = match saved.mode {
                AssistantMode::Ask => AssistantDockTab::Ask,
                AssistantMode::Check => AssistantDockTab::Check,
                AssistantMode::Research => AssistantDockTab::Research,
            };
            let interrupted = !saved.interrupted_prompts.is_empty();
            let legacy = saved.id.is_empty();
            let title = refined_titles.remove(&index).unwrap_or_else(|| {
                if saved.title.trim().is_empty() {
                    "New conversation".to_owned()
                } else {
                    saved.title.clone()
                }
            });
            let mut prompt_history = AssistantThread::default();
            if saved.prompt_history.is_empty() {
                // Older files did not retain the ordering of interrupted requests.
                for prompt in saved
                    .turns
                    .iter()
                    .map(|turn| &turn.question)
                    .chain(&saved.interrupted_prompts)
                {
                    prompt_history.record_prompt(prompt);
                }
            } else {
                for prompt in &saved.prompt_history {
                    prompt_history.record_prompt(prompt);
                }
            }
            let thread = AssistantThread {
                mode: if tab == AssistantDockTab::Check { AssistantDockTab::Ask } else { tab },
                id: if saved.id.is_empty() { stable_id_string(&research_import_nonce()) } else { saved.id },
                title,
                auto_title: saved.auto_title || legacy,
                menu_open: false,
                list_open: false,
                conversation_search: String::new(),
                conversation_menu: None,
            conversation_menu_point: None,
            selection_attachment: None,
                renaming: false,
                rename_draft: String::new(),
                confirming_delete: false,
                draft_editor: text_editor::Content::with_text(&saved.draft),
                draft: saved.draft,
                draft_undo: Vec::new(),
                draft_redo: Vec::new(),
                prompt_history: prompt_history.prompt_history,
                prompt_browse: None,
                presentation_turn_limit: 20,
                history_away_from_latest: false,
                history_scroll_request: 0,
                turns: saved.turns.into_iter().map(|turn| AssistantTurn { mode: turn.mode.map(AssistantDockTab::from_mode).unwrap_or(tab), question: turn.question, result: turn.result }).collect(),
                pending: None,
                progress: Default::default(),
                error: interrupted.then(|| "A previous request was interrupted and not sent again. The provider may still have charged for it.".into()),
                next_request: 0,
                note_proposal: saved.note_proposal,
                edit_proposal: None,
                interrupted_modes: (0..saved.interrupted_prompts.len()).map(|i| saved.interrupted_modes.get(i).copied().map(AssistantDockTab::from_mode).unwrap_or(tab)).collect(),
                interrupted_prompts: saved.interrupted_prompts,
                confirming_clear: false,
                expanded_context: BTreeSet::new(),
                expanded_findings: BTreeSet::new(),
                context_controls_open: false,
                pinned_context: saved.pinned_context.into_iter().collect(),
                excluded_context: saved.excluded_context.into_iter().collect(),
                context_scope: if saved.selection_only { None } else { saved.context_scope },
                selection_only: saved.selection_only,
                reference_selected: 0,
                reference_dismissed: false,
                reference_menu: None,
                explicit_notes: None,
                research_import: saved.research_import.map(restore_research_import),
            };
            if !ids.insert(thread.id.clone()) {
                return Err("Assistant history has invalid conversation identities; the existing file was preserved.".into());
            }
            if restored.is_empty() || (saved.active && !active_selected) {
                active_selected |= saved.active;
                if let Some(previous) = restored.insert(AssistantDockTab::Ask, thread) {
                    archived.insert(previous.id.clone(), (tab, previous));
                }
            } else {
                archived.insert(thread.id.clone(), (tab, thread));
            }
        }
        if let Some(draft) = snapshot.research_import {
            let no_active = restored.is_empty();
            let active_research = restored
                .get(&AssistantDockTab::Ask)
                .is_some_and(|thread| thread.mode == AssistantDockTab::Research);
            let archived_research = archived.iter().find_map(|(id, (_, thread))| {
                (thread.mode == AssistantDockTab::Research).then(|| id.clone())
            });
            let thread = if active_research {
                restored
                    .get_mut(&AssistantDockTab::Ask)
                    .expect("active research checked")
            } else {
                let id = archived_research.unwrap_or_else(|| {
                    let thread = AssistantThread {
                        mode: AssistantDockTab::Research,
                        ..AssistantThread::new()
                    };
                    let id = thread.id.clone();
                    archived.insert(id.clone(), (AssistantDockTab::Research, thread));
                    id
                });
                &mut archived
                    .get_mut(&id)
                    .expect("research conversation inserted")
                    .1
            };
            if thread.research_import.is_some() {
                return Err("Assistant history has conflicting research drafts; the existing file was preserved.".into());
            }
            thread.research_import = Some(restore_research_import(draft));
            if no_active {
                let id = thread.id.clone();
                let (_, thread) = archived
                    .remove(&id)
                    .expect("research conversation inserted");
                restored.insert(AssistantDockTab::Ask, thread);
            }
        }
        if let Some(thread) = restored.get(&AssistantDockTab::Ask) {
            self.last_assistant_tab = thread.mode;
            if self.assistant_tab != AssistantDockTab::Notes {
                self.assistant_tab = thread.mode;
            }
        }
        self.assistant_threads = restored;
        self.assistant_archived_threads = archived;
        Ok(())
    }

    pub(crate) fn research_import(&self) -> Option<&ResearchImportDraft> {
        self.assistant_thread(AssistantDockTab::Research)
            .and_then(|thread| thread.research_import.as_ref())
    }

    fn research_import_mut(&mut self) -> Option<&mut ResearchImportDraft> {
        self.assistant_thread_mut(AssistantDockTab::Research)
            .research_import
            .as_mut()
    }

    fn research_thread_for_import(&mut self, nonce: [u8; 16]) -> Option<&mut AssistantThread> {
        if self
            .assistant_threads
            .get(&AssistantDockTab::Ask)
            .and_then(|thread| thread.research_import.as_ref())
            .is_some_and(|draft| draft.nonce == nonce)
        {
            return self.assistant_threads.get_mut(&AssistantDockTab::Ask);
        }
        self.assistant_archived_threads
            .values_mut()
            .find_map(|(_, thread)| {
                (thread
                    .research_import
                    .as_ref()
                    .is_some_and(|draft| draft.nonce == nonce))
                .then_some(thread)
            })
    }

    pub(crate) fn active_research_originals(&self) -> &[ResearchOriginalView] {
        self.editor
            .pane(EditorPane::Primary)
            .active_document()
            .and_then(|document| self.research_originals.get(document))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn assistant_source_is_current(
        &self,
        source: &parchmint_assistant_api::ContextPassage,
    ) -> bool {
        if let Some(original) = &source.original {
            self.node_for_document(&source.document_id).is_some()
                && self
                    .research_originals
                    .get(&source.document_id)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            stable_id_string(item.source_id.as_bytes()) == original.source_id
                                && item.sha256 == original.sha256
                        })
                    })
        } else {
            self.node_for_document(&source.document_id).is_some()
                && self.editor.document_revision(&source.document_id)
                    == Some(source.document_revision)
        }
    }

    pub(crate) fn complete_research_import(&mut self, nonce: [u8; 16], success: bool) {
        if let Some(thread) = self.research_thread_for_import(nonce) {
            if success {
                thread.research_import = None;
            } else if let Some(draft) = thread.research_import.as_mut() {
                draft.pending = false;
            }
        }
    }

    pub(crate) fn fail_research_import_before_mutation(&mut self, nonce: [u8; 16], error: String) {
        if let Some(draft) = self
            .research_thread_for_import(nonce)
            .and_then(|thread| thread.research_import.as_mut())
        {
            draft.pending = false;
            draft.error = Some(error);
        }
    }

    pub(crate) fn research_destinations(&self) -> Vec<ResearchDestination> {
        let canonical = stable_id_string(ProjectSection::Research.root_id().as_bytes());
        let root = if self.explorer.nodes.contains_key(&canonical) {
            canonical
        } else {
            "research".to_owned()
        };
        fn visit(
            explorer: &ExplorerState,
            id: &str,
            prefix: &str,
            rows: &mut Vec<ResearchDestination>,
        ) {
            let Some(node) = explorer.nodes.get(id) else {
                return;
            };
            if !matches!(
                node.kind,
                HierarchyNodeKind::Root | HierarchyNodeKind::Group
            ) {
                return;
            }
            let label = if prefix.is_empty() {
                node.title.clone()
            } else {
                format!("{prefix} / {}", node.title)
            };
            rows.push(ResearchDestination {
                id: id.to_owned(),
                label: label.clone(),
            });
            for child in &node.children {
                visit(explorer, child, &label, rows);
            }
        }
        let mut rows = Vec::new();
        visit(&self.explorer, &root, "", &mut rows);
        rows
    }

    pub(crate) fn cancel_assistant_requests(&mut self) {
        let mut interrupted = false;
        for thread in self.assistant_threads.values_mut().chain(
            self.assistant_archived_threads
                .values_mut()
                .map(|(_, thread)| thread),
        ) {
            if let Some(pending) = thread.pending.take() {
                pending
                    .cancelled
                    .store(true, std::sync::atomic::Ordering::Release);
                thread.progress = Default::default();
                if pending.edit_origin.is_none() {
                    thread.remember_interrupted(pending.prompt, pending.mode);
                }
                thread.error = Some("The request was interrupted and will not be sent again. The provider may still charge for it.".into());
                interrupted = true;
            }
        }
        self.assistant_history_touched |= interrupted;
    }

    pub(crate) fn shortcut_settings_mut(&mut self) -> &mut SettingsState {
        &mut self.settings
    }

    pub(crate) fn apply_ui_zoom(&mut self, percent: u16) {
        self.settings.ui_zoom_percent = percent;
    }

    pub(crate) fn apply_appearance_mode(&mut self, appearance: AppearanceMode) {
        self.settings.appearance = appearance;
    }

    pub fn global_search(&self) -> &GlobalSearchState {
        &self.global_search
    }

    pub fn replacement_preview(&self) -> &ReplacementPreviewState {
        &self.replacement_preview
    }

    pub fn history(&self) -> &HistoryState {
        &self.history
    }

    pub fn history_scope_label(&self) -> String {
        if let Some(group) = &self.history.group_filter {
            return self
                .explorer
                .row(group)
                .map_or("Unavailable group", |row| row.title)
                .to_owned();
        }
        self.history.active_document_filter().map_or_else(
            || "Project history".to_owned(),
            |id| {
                self.explorer
                    .breadcrumb_for_document(id)
                    .map(|parts| parts.join(" > "))
                    .unwrap_or_else(|| "Unavailable document".to_owned())
            },
        )
    }

    pub fn can_restore_history_document(&self, checkpoint_id: &str) -> bool {
        self.history.active_document_filter().is_some_and(|id| {
            self.explorer.contains_document(id)
                && self.history.preview().is_some_and(|preview| {
                    preview.checkpoint.checkpoint_id == checkpoint_id
                        && preview
                            .document
                            .as_ref()
                            .is_some_and(|document| document.document_id == id)
                })
        })
    }

    /// Native integration supplies the authoritative current document only
    /// while a History preview is being shown.
    pub fn set_history_current_document(&mut self, document: Option<HistoryCurrentDocument>) {
        self.history.current_document = document;
        self.history.comparison = None;
    }

    pub fn complete_history_workflow(&mut self) {
        if matches!(self.modal, Some(ProjectModal::HistoryRestoring { .. })) {
            self.modal = None;
        }
        self.history.creating_named_snapshot = false;
        self.history.named_snapshot_draft.clear();
        self.history.error = None;
    }

    pub fn begin_history_load_more(&mut self) {
        self.history.loading_more = self.history.next_cursor.is_some();
        self.history.error = None;
    }

    pub fn finish_history_page(&mut self, next_cursor: Option<String>) {
        self.history.next_cursor = next_cursor;
        self.history.loading_more = false;
    }

    pub fn fail_history_workflow(&mut self, error: String) {
        self.history.creating_named_snapshot = false;
        self.history.error = Some(error.clone());
        self.report_error("history", error);
    }

    /// Records the technical cause locally and opens the shared modal language
    /// with safe, actionable copy for the author.
    pub fn report_error(&mut self, operation: &'static str, error: impl Into<String>) {
        self.drop_preview = None;
        #[cfg(feature = "diagnostics")]
        let error = error.into();
        #[cfg(not(feature = "diagnostics"))]
        let _ = error;
        #[cfg(feature = "diagnostics")]
        let session = self.session.to_string();
        #[cfg(feature = "diagnostics")]
        let revision = self.project_revision.to_string();
        #[cfg(feature = "diagnostics")]
        diagnostics::event!(
            DiagnosticLevel::Error,
            "ui.user-error",
            "presented",
            &[
                ("operation", operation),
                ("session", &session),
                ("project_revision", &revision),
                ("error", &error),
            ],
        );
        self.modal = Some(ProjectModal::Error {
            title: project_error_title(operation).to_owned(),
            detail: project_error_detail(operation).to_owned(),
        });
    }

    pub fn recently_deleted(&self) -> &RecentlyDeletedState {
        &self.recently_deleted
    }

    pub fn selected_deleted_preview_effect(&self) -> Option<ProjectEffect> {
        let node_id = self.recently_deleted.selected_item_id.as_ref()?;
        let item = self.recently_deleted.items.get(node_id)?;
        if item.preview.is_some() {
            return None;
        }
        Some(ProjectEffect::PreviewDeleted {
            node_id: node_id.clone(),
            checkpoint_id: item.restoring_checkpoint_id.clone()?,
            document_id: item.preview_document_id.clone()?,
        })
    }

    pub fn export(&self) -> &ExportViewState {
        &self.export
    }

    pub fn save(&self) -> &SaveViewState {
        &self.save
    }

    pub fn content_state(&self) -> &ContentState {
        &self.content_state
    }

    pub fn recovery(&self) -> &RecoveryState {
        &self.recovery
    }

    /// Resolves recovery document IDs against the current project hierarchy.
    /// The recovery service supplies no recovered word count or last-edit time.
    pub fn recovery_summary(&self) -> Vec<RecoveryDocumentSummary<'_>> {
        self.recovery
            .affected_documents()
            .iter()
            .map(|(document_id, revision)| RecoveryDocumentSummary {
                document_id,
                display_title: self.explorer.title_for_document(document_id),
                recovered_word_count: None,
                last_edit: None,
                revision: *revision,
            })
            .collect()
    }

    pub(crate) fn begin_closing_draft(&mut self, pane: EditorPane, document: &str) -> bool {
        if self.editor.scratch_is_pending(document) {
            self.close_after_promotion = Some((pane, document.to_owned()));
            return true;
        }
        let other = match pane {
            EditorPane::Primary => EditorPane::Companion,
            EditorPane::Companion => EditorPane::Primary,
        };
        if self
            .editor
            .pane(other)
            .tabs()
            .iter()
            .any(|tab| tab.id() == document)
        {
            return false;
        }
        let unfiled = stable_id_string(ProjectSection::Unfiled.root_id().as_bytes());
        let Some(node) = self.explorer.nodes.values().find(|node| {
            node.document_id.as_deref() == Some(document) && node.section_id == unfiled
        }) else {
            return false;
        };
        self.modal = Some(ProjectModal::SaveBeforeClosing {
            pane,
            document_id: document.to_owned(),
            node_id: node.id.clone(),
            title: node.title.clone(),
        });
        true
    }

    pub(crate) fn remap_promoted_close(&mut self, scratch: &str, document: &str) {
        if let Some((_, id)) = &mut self.close_after_promotion
            && id == scratch
        {
            *id = document.to_owned();
        }
    }

    pub(crate) fn take_promoted_close(&mut self, document: &str) -> Option<(EditorPane, String)> {
        if self
            .close_after_promotion
            .as_ref()
            .is_some_and(|(_, id)| id == document)
        {
            self.close_after_promotion.take()
        } else {
            None
        }
    }

    pub(crate) fn take_filed_close(&mut self) -> Option<(EditorPane, String)> {
        self.close_after_filing.take()
    }

    pub(crate) fn begin_filing_active_draft(&mut self) -> bool {
        if self.modal.is_some() {
            return false;
        }
        let Some(document) = self
            .editor
            .pane(self.editor.focused_pane())
            .active_document()
        else {
            return false;
        };
        let unfiled = stable_id_string(ProjectSection::Unfiled.root_id().as_bytes());
        let (node_id, title) = if self.editor.scratch(document).is_some() {
            if self.editor.scratch_is_pending(document) {
                return false;
            }
            (document.to_owned(), "Untitled".to_owned())
        } else if let Some(node) = self.explorer.nodes.values().find(|node| {
            node.document_id.as_deref() == Some(document) && node.section_id == unfiled
        }) {
            (node.id.clone(), node.title.clone())
        } else {
            return false;
        };
        self.modal = Some(ProjectModal::FileDraft {
            node_id,
            title,
            parent_id: stable_id_string(ProjectSection::Manuscript.root_id().as_bytes()),
        });
        true
    }

    pub(crate) fn draft_destinations(&self) -> Vec<(String, String)> {
        let unfiled = stable_id_string(ProjectSection::Unfiled.root_id().as_bytes());
        self.explorer
            .preorder_ids()
            .into_iter()
            .filter_map(|id| {
                let node = &self.explorer.nodes[id];
                if node.section_id == unfiled || node.kind == HierarchyNodeKind::Document {
                    return None;
                }
                let mut path = vec![node.title.as_str()];
                let mut parent = node.parent.as_deref();
                while let Some(ancestor) = parent.and_then(|id| self.explorer.nodes.get(id)) {
                    path.push(&ancestor.title);
                    parent = ancestor.parent.as_deref();
                }
                path.reverse();
                Some((id.to_owned(), path.join(" > ")))
            })
            .collect()
    }

    pub(crate) fn node_for_document(&self, document: &str) -> Option<String> {
        self.explorer
            .nodes
            .values()
            .find(|node| node.document_id.as_deref() == Some(document))
            .map(|node| node.id.clone())
    }

    pub(crate) fn history_document_choices(&self) -> Vec<(&str, &str)> {
        self.explorer
            .preorder_ids()
            .into_iter()
            .filter_map(|id| {
                let node = &self.explorer.nodes[id];
                node.document_id
                    .as_deref()
                    .map(|document| (document, node.title.as_str()))
            })
            .collect()
    }

    fn group_comment_effects(&self) -> Vec<ProjectEffect> {
        let InspectorContext::Group { group_id } = self.editor.inspector_context() else {
            return Vec::new();
        };
        let documents = self.descendant_documents(group_id);
        if documents.is_empty() {
            Vec::new()
        } else {
            vec![ProjectEffect::LoadCommentDocuments(documents)]
        }
    }

    fn descendant_documents(&self, group: &str) -> Vec<String> {
        let mut pending = vec![group.to_owned()];
        let mut documents = Vec::new();
        while let Some(id) = pending.pop() {
            if let Some(node) = self.explorer.nodes.get(&id) {
                documents.extend(node.document_id.iter().cloned());
                pending.extend(node.children.iter().cloned());
            }
        }
        documents
    }

    pub(crate) fn draft_tree(&self) -> Vec<(String, String, usize, bool, bool)> {
        fn visit(
            workspace: &ProjectWorkspace,
            id: &str,
            depth: usize,
            rows: &mut Vec<(String, String, usize, bool, bool)>,
        ) {
            let node = &workspace.explorer.nodes[id];
            if node.kind == HierarchyNodeKind::Document {
                return;
            }
            let children = node
                .children
                .iter()
                .filter(|id| workspace.explorer.nodes[*id].kind != HierarchyNodeKind::Document)
                .cloned()
                .collect::<Vec<_>>();
            let expanded = workspace.draft_expanded.contains(id);
            rows.push((
                id.to_owned(),
                node.title.clone(),
                depth,
                !children.is_empty(),
                expanded,
            ));
            if expanded {
                for child in children {
                    visit(workspace, &child, depth + 1, rows);
                }
            }
        }
        let mut rows = Vec::new();
        for id in &self.explorer.roots {
            if self.explorer.nodes[id].section_id
                != stable_id_string(ProjectSection::Unfiled.root_id().as_bytes())
            {
                visit(self, id, 0, &mut rows);
            }
        }
        rows
    }

    pub fn modal(&self) -> Option<ProjectModal> {
        self.modal
            .clone()
            .or_else(|| self.settings_manager.map(ProjectModal::ManageSettings))
    }

    pub fn editor(&self) -> &EditorWorkspace {
        &self.editor
    }

    pub fn editor_mut(&mut self) -> &mut EditorWorkspace {
        self.cards_grid_cache.get_mut().take();
        self.cards_word_counts_cache.get_mut().take();
        &mut self.editor
    }

    /// Per-pane document paths for editor chrome. These reflect each pane's
    /// active tab, so companion context never follows Explorer selection.
    pub(crate) fn active_editor_breadcrumbs(&self) -> BTreeMap<EditorPane, Vec<String>> {
        [EditorPane::Primary, EditorPane::Companion]
            .into_iter()
            .filter_map(|pane| {
                let document_id = self.editor.pane(pane).active_document()?;
                let breadcrumb = self
                    .explorer
                    .breadcrumb_for_document(document_id)?
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                Some((pane, breadcrumb))
            })
            .collect()
    }

    pub const fn project_session(&self) -> u64 {
        self.session
    }

    pub const fn project_revision(&self) -> u64 {
        self.project_revision
    }

    pub(crate) fn assistant_note_tree_hash(&self) -> Option<[u8; 32]> {
        let entries = self
            .explorer
            .nodes
            .values()
            .map(|node| {
                let kind = match node.kind {
                    HierarchyNodeKind::Root => 0,
                    HierarchyNodeKind::Group => 1,
                    HierarchyNodeKind::Document => 2,
                };
                Some(parchmint_ui_api::AssistantNoteTreeEntry {
                    node: parchmint_domain::NodeId::from_bytes(stable_id_bytes(&node.id)?),
                    parent: match node.parent.as_deref() {
                        Some(id) => {
                            Some(parchmint_domain::NodeId::from_bytes(stable_id_bytes(id)?))
                        }
                        None => None,
                    },
                    kind,
                    root_section: if kind == 0 {
                        Some(ProjectSection::ALL.into_iter().find(|section| {
                            stable_id_string(section.root_id().as_bytes()) == node.section_id
                        })?)
                    } else {
                        None
                    },
                    document: match node.document_id.as_deref() {
                        Some(id) => Some(parchmint_domain::DocumentId::from_bytes(
                            stable_id_bytes(id)?,
                        )),
                        None => None,
                    },
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(parchmint_ui_api::assistant_note_tree_hash(
            self.project_id?,
            entries,
        ))
    }

    /// Accepts the revision from a completed persistence refresh while keeping
    /// local editor and Inspector drafts intact. Full snapshot reconciliation
    /// is intentionally reserved for structural workflows.
    pub(crate) fn accept_persisted_revision(&mut self, revision: u64) {
        self.project_revision = self.project_revision.max(revision);
    }

    pub const fn shell_context_is_retained(&self) -> bool {
        true
    }

    pub fn workspace_snapshot(
        &self,
        layout: &crate::ShellLayout,
        destination: RibbonDestination,
    ) -> WorkspaceSnapshot {
        let mut tabs = Vec::new();
        let mut views = BTreeMap::new();
        for pane in [EditorPane::Primary, EditorPane::Companion] {
            let pane_state = self.editor.pane(pane);
            for tab in pane_state.tabs() {
                let Some(node_id) = self.explorer.node_id_for_document(tab.id()) else {
                    continue;
                };
                let Some(node) = stable_id_bytes(node_id).map(parchmint_domain::NodeId::from_bytes)
                else {
                    continue;
                };
                tabs.push(OpenTabState {
                    view: pane_state.view(),
                    node,
                });
            }
            if let Some(document) = pane_state.active_document()
                && let Some(node_id) = self.explorer.node_id_for_document(document)
                && let Some(node) =
                    stable_id_bytes(node_id).map(parchmint_domain::NodeId::from_bytes)
            {
                views.insert(
                    pane_state.view(),
                    SavedViewState {
                        node,
                        scroll_offset: pane_state.scroll_offset().max(0.0).round() as u64,
                    },
                );
            }
        }
        WorkspaceSnapshot {
            layout: PaneLayout {
                explorer_width: layout.explorer_width(),
                inspector_width: layout.inspector_width(),
                split_ratio: self.editor.split_ratio(),
                explorer_collapsed: !layout.explorer_is_visible(),
                inspector_collapsed: !layout.inspector_is_visible(),
                companion_open: self.editor.companion_is_visible(),
            },
            explorer: ExplorerWorkspaceState {
                expanded_sections: self
                    .explorer
                    .expanded
                    .iter()
                    .filter_map(|id| stable_id_bytes(id))
                    .map(parchmint_domain::NodeId::from_bytes)
                    .collect(),
                selected_nodes: self
                    .explorer
                    .selected
                    .iter()
                    .filter_map(|id| stable_id_bytes(id))
                    .map(parchmint_domain::NodeId::from_bytes)
                    .collect(),
            },
            tabs,
            active_view: Some(self.editor.pane(self.editor.focused_pane()).view()),
            views,
            mode: if destination == RibbonDestination::Cards {
                WorkspaceMode::Cards
            } else {
                WorkspaceMode::Editor
            },
            cards_section: stable_id_bytes(&self.cards_section)
                .map(parchmint_domain::NodeId::from_bytes),
        }
    }

    pub fn apply_workspace_snapshot(&mut self, snapshot: &WorkspaceSnapshot) -> RibbonDestination {
        self.explorer.expanded = snapshot
            .explorer
            .expanded_sections
            .iter()
            .map(|node| stable_id_string(node.as_bytes()))
            .filter(|node| self.explorer.nodes.contains_key(node))
            .collect();
        self.explorer.selected = snapshot
            .explorer
            .selected_nodes
            .iter()
            .map(|node| stable_id_string(node.as_bytes()))
            .filter(|node| self.explorer.nodes.contains_key(node))
            .collect();
        self.explorer.normalize_selection();
        self.explorer.selection_anchor = self
            .explorer
            .selected_ids()
            .last()
            .map(|id| (*id).to_owned());
        if let Some(section) = snapshot.cards_section {
            let section = stable_id_string(section.as_bytes());
            if self.explorer.roots.contains(&section) {
                self.cards_section = section;
            }
        }
        self.sync_selection_context();
        let tabs = snapshot
            .tabs
            .iter()
            .filter_map(|tab| {
                let node_id = stable_id_string(tab.node.as_bytes());
                let row = self.explorer.row(&node_id)?;
                Some((
                    tab.view,
                    TabSpec::new(row.document_id?.to_owned(), row.title.to_owned()),
                ))
            })
            .collect();
        let scroll_offsets = snapshot
            .views
            .iter()
            .map(|(view, state)| (*view, state.scroll_offset as f32))
            .collect();
        let active_documents = snapshot
            .views
            .iter()
            .filter_map(|(view, state)| {
                let node_id = stable_id_string(state.node.as_bytes());
                self.explorer
                    .row(&node_id)?
                    .document_id
                    .map(|document| (*view, document.to_owned()))
            })
            .collect();
        self.editor.restore_workspace_views(
            tabs,
            snapshot.active_view,
            &scroll_offsets,
            &active_documents,
        );
        let unfiled = stable_id_string(ProjectSection::Unfiled.root_id().as_bytes());
        self.editor.restore_draft_tabs(
            self.explorer
                .nodes
                .values()
                .filter(|node| node.section_id == unfiled)
                .filter_map(|node| {
                    node.document_id
                        .as_ref()
                        .map(|id| TabSpec::new(id, &node.title))
                }),
        );
        self.editor.set_split_ratio(snapshot.layout.split_ratio);
        self.editor.set_companion_visible(false);
        match snapshot.mode {
            WorkspaceMode::Editor => RibbonDestination::Editor,
            WorkspaceMode::Cards => RibbonDestination::Cards,
        }
    }

    fn sync_selection_context(&mut self) {
        self.sync_metadata_editors();
        let Some(node_id) = self
            .explorer
            .selected_ids()
            .first()
            .map(|id| (*id).to_owned())
        else {
            return;
        };
        let Some(node) = self.explorer.nodes.get(&node_id) else {
            return;
        };
        let context = match node.kind {
            HierarchyNodeKind::Document => InspectorContext::Document {
                document_id: node
                    .document_id
                    .clone()
                    .expect("document hierarchy nodes have document ids"),
            },
            HierarchyNodeKind::Root | HierarchyNodeKind::Group => {
                self.editor
                    .set_group_comment_documents(self.descendant_documents(&node_id));
                InspectorContext::Group { group_id: node_id }
            }
        };
        self.editor
            .update(EditorMessage::SetInspectorContext(context));
    }

    /// Reveals the active document from the focused editor pane in Explorer.
    /// The containing hierarchy remains the shared selection, so Inspector and
    /// Cards stay synchronized with editor navigation.
    pub fn reveal_focused_editor_document(&mut self) {
        let document_id = self
            .editor
            .pane(self.editor.focused_pane())
            .active_document()
            .map(str::to_owned);
        if document_id.is_some_and(|document_id| self.explorer.reveal_document(&document_id)) {
            self.sync_selection_context();
        }
    }

    pub fn begin_session(&mut self, session: u64, project_revision: u64) {
        self.session = session;
        self.project_revision = project_revision;
        self.pending.clear();
        self.next_request = 0;
        self.tree_clipboard = None;
        self.explorer.cancel_cut();
        #[cfg(feature = "diagnostics")]
        diagnostics::event!(
            DiagnosticLevel::Info,
            "ui.project-session",
            "started",
            &[
                ("session", &session.to_string()),
                ("project_revision", &project_revision.to_string())
            ],
        );
    }

    /// Blocks editable presentation while the startup recovery journal is
    /// reconciled for this exact project session.
    pub fn begin_recovery_reconciliation(&mut self) -> ProjectTaskTicket {
        self.content_state = ContentState::Loading;
        self.recovery.resolving = true;
        self.recovery.error = None;
        self.begin_task(ProjectTask::ReconcileRecovery)
    }

    pub(crate) fn has_pending_tasks(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Starts one task and invalidates an older request for the same task key.
    pub fn begin_task(&mut self, task: ProjectTask) -> ProjectTaskTicket {
        self.next_request = self.next_request.saturating_add(1);
        self.pending
            .retain(|pending, _| !same_task_family(pending, &task));
        let ticket = ProjectTaskTicket {
            session: self.session,
            task: task.clone(),
            request: self.next_request,
            captured_project_revision: self.project_revision,
        };
        self.pending.insert(task, ticket.clone());
        ticket
    }

    /// Accepts only the exact live session/task/request and a matching payload.
    pub fn accept_completion(&mut self, completion: ProjectTaskCompletion) -> bool {
        let ticket = completion.ticket();
        let stale = ticket.session != self.session
            || self.pending.get(&ticket.task) != Some(ticket)
            || !self.ticket_revision_is_live(ticket);
        if stale
            || !project_payload_matches(&ticket.task, completion.payload())
            || !project_payload_claim_is_exact(&ticket.task, completion.payload())
        {
            #[cfg(feature = "diagnostics")]
            diagnostics::event!(
                if stale {
                    DiagnosticLevel::Trace
                } else {
                    DiagnosticLevel::Warn
                },
                "ui.project-task",
                if stale {
                    "ignored stale completion"
                } else {
                    "ignored invalid completion"
                },
                &[("task", project_task_name(&ticket.task))],
            );
            return false;
        }
        let keep_streaming = matches!(
            completion.payload(),
            ProjectTaskPayload::SearchBatch {
                finished: false,
                ..
            } | ProjectTaskPayload::ExportPlanning
                | ProjectTaskPayload::ExportProgress { .. }
                | ProjectTaskPayload::ExportCommitting
        );
        let task = ticket.task.clone();
        let failure = match completion.payload() {
            ProjectTaskPayload::Failed(error) => Some((project_task_name(&task), error.clone())),
            _ => None,
        };
        let accepted = self.apply_completion(completion);
        if accepted && !keep_streaming {
            self.pending.remove(&task);
        }
        if accepted && let Some((operation, error)) = failure {
            self.report_error(operation, error);
        }
        accepted
    }

    pub fn update(&mut self, message: ProjectMessage) -> Vec<ProjectEffect> {
        let effects = self.update_inner(message);
        if self.settings_baseline.is_none() {
            return effects;
        }
        let mut immediate = Vec::new();
        for effect in effects {
            if matches!(
                effect,
                ProjectEffect::UpsertStyle(_)
                    | ProjectEffect::DeleteStyle(_)
                    | ProjectEffect::UpsertMetadataField(_)
                    | ProjectEffect::DeleteMetadataField(_)
                    | ProjectEffect::ReorderMetadataField { .. }
            ) {
                // Keep only the latest definition while typing. Save should
                // apply one update per edited definition, not one per keystroke.
                let previous = self
                    .settings_effects
                    .iter()
                    .position(|old| match (old, &effect) {
                        (ProjectEffect::UpsertStyle(a), ProjectEffect::UpsertStyle(b)) => {
                            a.id == b.id
                        }
                        (
                            ProjectEffect::UpsertMetadataField(a),
                            ProjectEffect::UpsertMetadataField(b),
                        ) => a.id == b.id,
                        _ => false,
                    });
                if let Some(index) = previous {
                    self.settings_effects[index] = effect;
                } else {
                    self.settings_effects.push(effect);
                }
            } else {
                immediate.push(effect);
            }
        }
        immediate
    }

    fn settings_has_pending_changes(&self) -> bool {
        let Some(baseline) = &self.settings_baseline else {
            return false;
        };
        self.settings.metadata_definitions != baseline.metadata_definitions
            || self.settings.metadata_order != baseline.metadata_order
            || self.settings.style_definitions != baseline.style_definitions
            || self.settings.style_order != baseline.style_order
            || self.settings.style_property_drafts != baseline.style_property_drafts
            || self
                .settings
                .new_metadata_field
                .as_ref()
                .is_some_and(|field| !field.label.is_empty())
    }

    fn update_inner(&mut self, message: ProjectMessage) -> Vec<ProjectEffect> {
        if self.settings.metadata_drag_source.is_none()
            && matches!(
                message,
                ProjectMessage::SetMetadataFieldDragTarget(_)
                    | ProjectMessage::CommitMetadataFieldDrag
                    | ProjectMessage::CancelMetadataFieldDrag
            )
        {
            return Vec::new();
        }
        if self.pointer_drag.is_none()
            && matches!(
                message,
                ProjectMessage::SetDragDestination(_)
                    | ProjectMessage::ClearDragDestination(_)
                    | ProjectMessage::PreviewHierarchyDrop { .. }
                    | ProjectMessage::LeaveHierarchySurface(_)
                    | ProjectMessage::CommitHierarchyDrag
            )
        {
            return Vec::new();
        }
        if !matches!(
            message,
            ProjectMessage::SetCardsScroll(_)
                | ProjectMessage::SetExplorerViewport { .. }
                | ProjectMessage::SelectHierarchy { .. }
                | ProjectMessage::OpenHierarchyContextMenu { .. }
                | ProjectMessage::CloseHierarchyContextMenu
                | ProjectMessage::PreviewHierarchyDrop { .. }
                | ProjectMessage::ManageSettings(_)
                | ProjectMessage::DismissModal
                | ProjectMessage::KeepEditingSettings
                | ProjectMessage::ConfirmDiscardSettings
                | ProjectMessage::BeginMetadataFieldDrag(_)
                | ProjectMessage::SetMetadataFieldDragTarget(_)
                | ProjectMessage::CancelMetadataFieldDrag
        ) {
            self.cards_grid_cache.get_mut().take();
            self.cards_word_counts_cache.get_mut().take();
        }
        if !matches!(
            &message,
            ProjectMessage::OpenHierarchyContextMenu { .. }
                | ProjectMessage::OpenTabContextMenu { .. }
                | ProjectMessage::OpenCommentContextMenu { .. }
                | ProjectMessage::CloseHierarchyContextMenu
        ) {
            self.hierarchy_context_menu = None;
            self.tab_context = None;
            self.comment_context = None;
        }
        if matches!(
            &message,
            ProjectMessage::SetAssistantProvider(_)
                | ProjectMessage::SetAssistantModel(_)
                | ProjectMessage::SetAssistantEndpoint(_)
                | ProjectMessage::SetAssistantAuthentication(_)
                | ProjectMessage::SetAssistantKey(_)
                | ProjectMessage::SetAssistantSessionOnly(_)
                | ProjectMessage::SetAssistantFunctionTools(_)
                | ProjectMessage::SetAssistantStreaming(_)
                | ProjectMessage::EditAssistantSystemPrompt(_)
                | ProjectMessage::RestoreAssistantSystemPrompt
                | ProjectMessage::SetAssistantBudget(_)
                | ProjectMessage::SetAssistantWarning(_)
                | ProjectMessage::SetAssistantResetDay(_)
                | ProjectMessage::SelectSettingsCategory(_)
                | ProjectMessage::CancelChatGptPlanConnection
                | ProjectMessage::ConfirmDiscardSettings
                | ProjectMessage::DismissModal
        ) {
            self.cancel_chatgpt_sign_in();
        }
        if matches!(
            &message,
            ProjectMessage::SelectAssistantTab(_)
                | ProjectMessage::NewAssistantConversation(_)
                | ProjectMessage::SelectAssistantConversation { .. }
        ) {
            for thread in self.assistant_threads.values_mut() {
                thread.reference_menu = None;
            }
        }
        if matches!(
            &message,
            ProjectMessage::BeginAssistantConversationRenameById(_)
                | ProjectMessage::BeginAssistantConversationDeleteById(_)
                | ProjectMessage::BeginAssistantConversationRename(_)
                | ProjectMessage::BeginAssistantConversationDelete(_)
        ) {
            for thread in self.assistant_threads.values_mut().chain(
                self.assistant_archived_threads
                    .values_mut()
                    .map(|(_, thread)| thread),
            ) {
                thread.renaming = false;
                thread.confirming_delete = false;
                thread.conversation_menu = None;
            }
        }
        match message {
            ProjectMessage::SelectAssistantTab(tab) => {
                self.assistant_tab = tab;
                if tab != AssistantDockTab::Notes {
                    self.last_assistant_tab = tab;
                    let thread = self.assistant_thread_mut(tab);
                    thread.mode = tab;
                    thread.explicit_notes = None;
                    thread.context_controls_open = false;
                }
                Vec::new()
            }
            ProjectMessage::NewAssistantConversation(tab) => {
                if tab == AssistantDockTab::Notes {
                    return Vec::new();
                }
                self.assistant_tab = tab;
                self.last_assistant_tab = tab;
                let current = self.assistant_thread_mut(tab);
                if current.auto_title
                    && current.turns.is_empty()
                    && current.draft.trim().is_empty()
                    && current.pending.is_none()
                    && current.interrupted_prompts.is_empty()
                    && current.research_import.is_none()
                    && current.edit_proposal.is_none()
                {
                    current.mode = tab;
                    current.title = "New conversation".into();
                    current.clear_draft();
                    current.error = None;
                    current.list_open = false;
                    current.conversation_menu = None;
                    current.renaming = false;
                    current.confirming_delete = false;
                    return Vec::new();
                }
                let titles = self
                    .assistant_threads
                    .get(&AssistantDockTab::Ask)
                    .into_iter()
                    .chain(
                        self.assistant_archived_threads
                            .values()
                            .map(|(_, thread)| thread),
                    )
                    .map(|thread| thread.title.clone())
                    .collect::<BTreeSet<_>>();
                let mut title = "New conversation".to_owned();
                let mut number = 2_u64;
                while titles.contains(&title) {
                    title = format!("New conversation {number}");
                    number = number.saturating_add(1);
                }
                let current = self.assistant_thread_mut(tab);
                let next = AssistantThread {
                    mode: tab,
                    title,
                    pinned_context: current.pinned_context.clone(),
                    excluded_context: current.excluded_context.clone(),
                    context_scope: current.context_scope.clone(),
                    selection_only: current.selection_only,
                    ..AssistantThread::new()
                };
                if let Some(previous) = self.assistant_threads.insert(AssistantDockTab::Ask, next) {
                    self.assistant_archived_threads
                        .insert(previous.id.clone(), (tab, previous));
                }
                Vec::new()
            }
            ProjectMessage::SelectAssistantConversation { tab, id } => {
                let exists = self
                    .assistant_threads
                    .get(&AssistantDockTab::Ask)
                    .is_some_and(|thread| thread.id == id)
                    || self.assistant_archived_threads.contains_key(&id);
                if !exists {
                    return Vec::new();
                }
                if self
                    .assistant_threads
                    .get(&AssistantDockTab::Ask)
                    .is_some_and(|thread| thread.id == id)
                {
                    let thread = self.assistant_thread_mut(tab);
                    thread.list_open = false;
                    let mode = thread.mode;
                    self.assistant_tab = mode;
                    self.last_assistant_tab = mode;
                    return Vec::new();
                }
                if !self.assistant_archived_threads.contains_key(&id) {
                    return Vec::new();
                }
                let (_, mut next) = self
                    .assistant_archived_threads
                    .remove(&id)
                    .expect("conversation checked");
                next.list_open = false;
                next.explicit_notes = None;
                next.reference_menu = None;
                self.assistant_tab = next.mode;
                self.last_assistant_tab = next.mode;
                if let Some(previous) = self.assistant_threads.insert(AssistantDockTab::Ask, next) {
                    self.assistant_archived_threads
                        .insert(previous.id.clone(), (tab, previous));
                }
                Vec::new()
            }
            ProjectMessage::SetAssistantConversationSearch(query) => {
                self.assistant_thread_mut(self.assistant_tab)
                    .conversation_search = query.chars().take(200).collect();
                Vec::new()
            }
            ProjectMessage::OpenAssistantConversationRowMenu { id, point } => {
                if self.assistant_conversation(&id).is_some() {
                    let tab = self.assistant_tab();
                    let thread = self.assistant_thread_mut(tab);
                    thread.conversation_menu = Some(id);
                    thread.conversation_menu_point = Some(point);
                }
                Vec::new()
            }
            ProjectMessage::ClearAssistantSelectionAttachment => {
                let tab = self.assistant_tab();
                self.assistant_thread_mut(tab).selection_attachment = None;
                Vec::new()
            }
            ProjectMessage::DraftResearchNote { .. } => Vec::new(),
            ProjectMessage::SetAssistantConversationRowMenu(id) => {
                let valid = id.filter(|id| self.assistant_conversation(id).is_some());
                let thread = self.assistant_thread_mut(self.assistant_tab);
                thread.conversation_menu = if thread.conversation_menu == valid {
                    None
                } else {
                    valid
                };
                Vec::new()
            }
            ProjectMessage::BeginAssistantConversationRenameById(id) => {
                self.assistant_thread_mut(self.assistant_tab)
                    .conversation_menu = None;
                if let Some(thread) = self.assistant_thread_by_id_mut(self.assistant_tab, &id) {
                    thread.rename_draft = thread.title.clone();
                    thread.renaming = true;
                    thread.confirming_delete = false;
                }
                Vec::new()
            }
            ProjectMessage::BeginAssistantConversationDeleteById(id) => {
                self.assistant_thread_mut(self.assistant_tab)
                    .conversation_menu = None;
                if let Some(thread) = self.assistant_thread_by_id_mut(self.assistant_tab, &id)
                    && !thread
                        .research_import
                        .as_ref()
                        .is_some_and(|draft| draft.pending || draft.uncertain)
                {
                    thread.confirming_delete = true;
                    thread.renaming = false;
                }
                Vec::new()
            }
            ProjectMessage::CancelAssistantConversationAction(id) => {
                if let Some(thread) = self.assistant_thread_by_id_mut(self.assistant_tab, &id) {
                    thread.renaming = false;
                    thread.confirming_delete = false;
                }
                self.assistant_thread_mut(self.assistant_tab)
                    .conversation_menu = None;
                Vec::new()
            }
            ProjectMessage::ToggleAssistantConversationList(tab) => {
                let thread = self.assistant_thread_mut(tab);
                thread.list_open = !thread.list_open;
                thread.conversation_search.clear();
                thread.conversation_menu = None;
                thread.menu_open = false;
                Vec::new()
            }
            ProjectMessage::ToggleAssistantConversationMenu(tab) => {
                let thread = self.assistant_thread_mut(tab);
                thread.menu_open = !thread.menu_open;
                thread.list_open = false;
                thread.renaming = false;
                thread.confirming_delete = false;
                Vec::new()
            }
            ProjectMessage::BeginAssistantConversationRename(tab) => {
                let thread = self.assistant_thread_mut(tab);
                thread.rename_draft = thread.title.clone();
                thread.renaming = true;
                thread.confirming_delete = false;
                Vec::new()
            }
            ProjectMessage::SetAssistantConversationName {
                tab,
                conversation_id,
                name,
            } => {
                if let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id)
                    && thread.renaming
                {
                    thread.rename_draft = name.chars().take(80).collect();
                }
                Vec::new()
            }
            ProjectMessage::CommitAssistantConversationRename {
                tab,
                conversation_id,
            } => {
                if let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id)
                    && thread.renaming
                    && !thread.rename_draft.trim().is_empty()
                {
                    thread.title = thread.rename_draft.trim().to_owned();
                    thread.auto_title = false;
                    thread.renaming = false;
                    thread.menu_open = false;
                }
                Vec::new()
            }
            ProjectMessage::BeginAssistantConversationDelete(tab) => {
                let thread = self.assistant_thread_mut(tab);
                if !thread
                    .research_import
                    .as_ref()
                    .is_some_and(|draft| draft.pending || draft.uncertain)
                {
                    thread.confirming_delete = true;
                    thread.renaming = false;
                }
                Vec::new()
            }
            ProjectMessage::CancelAssistantConversationDelete(tab) => {
                self.assistant_thread_mut(tab).confirming_delete = false;
                Vec::new()
            }
            ProjectMessage::ConfirmAssistantConversationDelete {
                tab: _,
                conversation_id,
            } => {
                let Some(target) = self.assistant_conversation(&conversation_id) else {
                    return Vec::new();
                };
                if !target.confirming_delete
                    || target
                        .research_import
                        .as_ref()
                        .is_some_and(|draft| draft.pending || draft.uncertain)
                {
                    return Vec::new();
                }
                let active = self
                    .assistant_threads
                    .get(&AssistantDockTab::Ask)
                    .is_some_and(|thread| thread.id == conversation_id);
                if !active {
                    if let Some((_, mut removed)) =
                        self.assistant_archived_threads.remove(&conversation_id)
                        && let Some(pending) = removed.pending.take()
                    {
                        pending
                            .cancelled
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    self.assistant_thread_mut(self.assistant_tab)
                        .conversation_menu = None;
                    return Vec::new();
                }
                let list_open = target.list_open;
                let search = target.conversation_search.clone();
                let mut removed = self
                    .assistant_threads
                    .remove(&AssistantDockTab::Ask)
                    .expect("conversation checked");
                if let Some(pending) = removed.pending.take() {
                    pending
                        .cancelled
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                let replacement = self
                    .assistant_archived_threads
                    .iter()
                    .next()
                    .map(|(id, _)| id.clone());
                #[allow(clippy::unwrap_or_default)]
                // A new conversation needs a fresh ID and title.
                let mut next = replacement
                    .and_then(|id| {
                        self.assistant_archived_threads
                            .remove(&id)
                            .map(|(_, thread)| thread)
                    })
                    .unwrap_or_else(AssistantThread::new);
                next.list_open = list_open;
                next.conversation_search = search;
                next.conversation_menu = None;
                self.assistant_tab = next.mode;
                self.last_assistant_tab = next.mode;
                self.assistant_threads.insert(AssistantDockTab::Ask, next);
                Vec::new()
            }
            ProjectMessage::RestoreAssistantRequest {
                conversation_id,
                index,
            } => {
                let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Ask, &conversation_id)
                else {
                    return Vec::new();
                };
                if thread.pending.is_some() || !thread.draft.is_empty() {
                    return Vec::new();
                }
                let Some(prompt) = thread.interrupted_prompts.get(index).cloned() else {
                    return Vec::new();
                };
                let mode = thread
                    .interrupted_modes
                    .get(index)
                    .copied()
                    .unwrap_or(thread.mode);
                let mode = if mode == AssistantDockTab::Check {
                    AssistantDockTab::Ask
                } else {
                    mode
                };
                thread.mode = mode;
                thread.prompt_browse = None;
                thread.explicit_notes = None;
                thread.draft_editor = text_editor::Content::with_text(&prompt);
                thread.draft = prompt;
                self.assistant_tab = mode;
                self.last_assistant_tab = mode;
                Vec::new()
            }
            ProjectMessage::AskWithDocumentNotes => {
                if self
                    .assistant_thread(AssistantDockTab::Ask)
                    .is_some_and(|thread| thread.pending.is_some() || thread.selection_only)
                {
                    return Vec::new();
                }
                self.update(ProjectMessage::SelectAssistantTab(AssistantDockTab::Ask));
                let thread = self.assistant_thread_mut(AssistantDockTab::Ask);
                if thread.draft.trim().is_empty() {
                    thread.draft = "What do my notes say?".into();
                    thread.draft_editor = text_editor::Content::with_text(&thread.draft);
                }
                let conversation_id = thread.id.clone();
                self.update(ProjectMessage::SetAssistantNotes {
                    conversation_id,
                    choice: AssistantNotesChoice::CurrentDocument,
                })
            }
            ProjectMessage::SetAssistantDraft {
                tab,
                conversation_id,
                value,
            } => {
                if let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id)
                    && thread.draft != value
                {
                    thread.prompt_browse = None;
                    thread.explicit_notes = None;
                    thread.draft_editor = text_editor::Content::with_text(&value);
                    thread.draft = value;
                    thread.reference_dismissed = false;
                    thread.reference_selected = 0;
                    thread.draft_undo.clear();
                    thread.draft_redo.clear();
                }
                Vec::new()
            }
            ProjectMessage::EditAssistantDraft {
                tab,
                conversation_id,
                action,
            } => {
                if let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id) {
                    let edited = action.is_edit();
                    if edited {
                        thread.prompt_browse = None;
                    }
                    let cursor = thread.draft_editor.cursor();
                    thread.draft_editor.perform(action);
                    if edited {
                        thread.reference_dismissed = false;
                        thread.reference_selected = 0;
                        let value = thread.draft_editor.text();
                        if thread.draft != value {
                            remember_assistant_draft(&mut thread.draft_undo, &thread.draft, cursor);
                            thread.draft_redo.clear();
                            thread.explicit_notes = None;
                            thread.draft = value;
                            if thread.error.as_deref() == Some(ASSISTANT_DRAFT_HISTORY_ERROR) {
                                thread.error = None;
                            }
                        }
                    }
                }
                Vec::new()
            }
            ProjectMessage::BrowseAssistantPrompt {
                tab,
                conversation_id,
                direction,
            } => {
                if let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id) {
                    thread.browse_prompt(direction);
                }
                Vec::new()
            }
            ProjectMessage::OpenAssistantReferenceMenu { node, point } => {
                let thread = self.assistant_thread_mut(self.assistant_tab);
                if thread.pinned_context.contains(&node) || thread.excluded_context.contains(&node)
                {
                    thread.reference_menu = Some((node, point));
                }
                Vec::new()
            }
            ProjectMessage::CloseAssistantReferenceMenu => {
                self.assistant_thread_mut(self.assistant_tab).reference_menu = None;
                Vec::new()
            }
            ProjectMessage::BeginAssistantReference => {
                let thread = self.assistant_thread_mut(self.assistant_tab);
                thread.prompt_browse = None;
                let cursor = thread.draft_editor.cursor();
                let previous = thread
                    .draft
                    .split('\n')
                    .nth(cursor.position.line)
                    .and_then(|line| line.get(..cursor.position.column))
                    .and_then(|prefix| prefix.chars().next_back());
                let token = if previous.is_some_and(|ch| !ch.is_whitespace()) {
                    " @"
                } else {
                    "@"
                };
                remember_assistant_draft(&mut thread.draft_undo, &thread.draft, cursor);
                thread.draft_redo.clear();
                thread
                    .draft_editor
                    .perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                        std::sync::Arc::new(token.to_owned()),
                    )));
                thread.draft = thread.draft_editor.text();
                thread.reference_dismissed = false;
                thread.reference_selected = 0;
                Vec::new()
            }
            ProjectMessage::ApplyResearchEdit { .. } => Vec::new(),
            ProjectMessage::DiscardResearchEdit {
                conversation_id,
                turn,
            } => {
                if let Some(turn) = self
                    .assistant_thread_by_id_mut(AssistantDockTab::Research, &conversation_id)
                    .and_then(|thread| thread.turns.get_mut(turn))
                {
                    turn.result.edit_proposal_target = None;
                }
                Vec::new()
            }
            ProjectMessage::MoveAssistantReference(delta) => {
                let count = self.assistant_reference_choices().len();
                let thread = self.assistant_thread_mut(self.assistant_tab);
                if count > 0 {
                    thread.reference_selected = (thread.reference_selected as i32 + delta)
                        .rem_euclid(count as i32)
                        as usize;
                }
                Vec::new()
            }
            ProjectMessage::DismissAssistantReference => {
                self.assistant_thread_mut(self.assistant_tab)
                    .reference_dismissed = true;
                Vec::new()
            }
            ProjectMessage::AttachAssistantReference(node) => {
                if self.explorer.title(&node).is_none() {
                    return Vec::new();
                }
                let range = self.assistant_reference_query().map(|(range, _)| range);
                let thread = self.assistant_thread_mut(self.assistant_tab);
                thread.excluded_context.remove(&node);
                thread.pinned_context.insert(node);
                thread.explicit_notes = None;
                if let Some(range) = range {
                    thread.prompt_browse = None;
                    remember_assistant_draft(
                        &mut thread.draft_undo,
                        &thread.draft,
                        thread.draft_editor.cursor(),
                    );
                    thread.draft_redo.clear();
                    thread.draft.replace_range(range.clone(), "");
                    thread.draft_editor = text_editor::Content::with_text(&thread.draft);
                    let prefix = &thread.draft[..range.start];
                    let line = prefix.bytes().filter(|b| *b == b'\n').count();
                    let column = prefix.rsplit('\n').next().unwrap_or("").len();
                    thread.draft_editor.move_to(text_editor::Cursor {
                        position: text_editor::Position { line, column },
                        selection: None,
                    });
                }
                thread.reference_dismissed = true;
                Vec::new()
            }
            ProjectMessage::UndoAssistantDraft {
                tab,
                conversation_id,
                redo,
            } => {
                if let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id) {
                    thread.prompt_browse = None;
                    let available = if redo {
                        !thread.draft_redo.is_empty()
                    } else {
                        !thread.draft_undo.is_empty()
                    };
                    if available && thread.draft.len() > ASSISTANT_DRAFT_HISTORY_BYTES {
                        thread.error = Some(ASSISTANT_DRAFT_HISTORY_ERROR.into());
                        return Vec::new();
                    }
                    let next = if redo {
                        thread.draft_redo.pop()
                    } else {
                        thread.draft_undo.pop()
                    };
                    if let Some(next) = next {
                        if redo {
                            remember_assistant_draft(
                                &mut thread.draft_undo,
                                &thread.draft,
                                thread.draft_editor.cursor(),
                            );
                        } else {
                            remember_assistant_draft(
                                &mut thread.draft_redo,
                                &thread.draft,
                                thread.draft_editor.cursor(),
                            );
                        }
                        thread.draft = next.text;
                        thread.draft_editor = text_editor::Content::with_text(&thread.draft);
                        thread.draft_editor.move_to(next.cursor);
                        thread.explicit_notes = None;
                        if thread.error.as_deref() == Some(ASSISTANT_DRAFT_HISTORY_ERROR) {
                            thread.error = None;
                        }
                    }
                }
                Vec::new()
            }
            ProjectMessage::ToggleAssistantContext { tab, turn } => {
                let thread = self.assistant_thread_mut(tab);
                if turn < thread.turns.len() && !thread.expanded_context.remove(&turn) {
                    thread.expanded_context.insert(turn);
                }
                Vec::new()
            }
            ProjectMessage::ShowEarlierAssistantTurns { conversation_id } => {
                if let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Ask, &conversation_id)
                {
                    thread.presentation_turn_limit = thread
                        .presentation_turn_limit
                        .max(20)
                        .saturating_add(20)
                        .min(thread.turns.len().max(20));
                }
                Vec::new()
            }
            ProjectMessage::SetAssistantHistoryAway {
                conversation_id,
                scroll_request,
                away,
            } => {
                if let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Ask, &conversation_id)
                    && thread.history_scroll_request == scroll_request
                {
                    thread.history_away_from_latest = away;
                }
                Vec::new()
            }
            ProjectMessage::JumpToLatestAssistant { conversation_id } => {
                if let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Ask, &conversation_id)
                {
                    thread.follow_latest();
                }
                Vec::new()
            }
            ProjectMessage::ScrollEarlierAssistantTurns {
                conversation_id,
                rendered_limit,
                scroll_request,
            } => {
                if self
                    .assistant_conversation(&conversation_id)
                    .is_some_and(|thread| {
                        thread.presentation_turn_limit.max(20) == rendered_limit
                            && thread.history_scroll_request == scroll_request
                    })
                {
                    self.update(ProjectMessage::ShowEarlierAssistantTurns { conversation_id })
                } else {
                    Vec::new()
                }
            }
            ProjectMessage::ToggleCheckFinding {
                conversation_id,
                turn,
                finding,
            } => {
                if let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Check, &conversation_id)
                    && thread
                        .turns
                        .get(turn)
                        .and_then(|turn| turn.result.check_report.as_ref())
                        .is_some_and(|report| finding < report.findings.len())
                    && !thread.expanded_findings.remove(&(turn, finding))
                {
                    thread.expanded_findings.insert((turn, finding));
                }
                Vec::new()
            }
            ProjectMessage::SetCheckDecision {
                conversation_id,
                turn,
                finding,
                decision,
            } => self
                .check_decision_candidate(&conversation_id, turn, finding, decision)
                .map(|record| ProjectEffect::SetContinuityDecision {
                    expected: self
                        .continuity_decisions
                        .get(&record.id)
                        .cloned()
                        .map(Box::new),
                    record: Box::new(record),
                })
                .into_iter()
                .collect(),
            ProjectMessage::ProposeCheckEdit { .. } | ProjectMessage::ApplyCheckEdit { .. } => {
                Vec::new()
            }
            ProjectMessage::DiscardCheckEdit { conversation_id } => {
                if let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Check, &conversation_id)
                {
                    thread.edit_proposal = None;
                }
                Vec::new()
            }
            ProjectMessage::ToggleAssistantContextControls(tab) => {
                if matches!(tab, AssistantDockTab::Ask | AssistantDockTab::Check) {
                    let thread = self.assistant_thread_mut(tab);
                    thread.context_controls_open = !thread.context_controls_open;
                }
                Vec::new()
            }
            ProjectMessage::SetActiveAssistantContextControls(open) => {
                let tab = self.assistant_tab;
                if matches!(tab, AssistantDockTab::Ask | AssistantDockTab::Check) {
                    self.assistant_thread_mut(tab).context_controls_open = open;
                }
                Vec::new()
            }
            ProjectMessage::SetAssistantContextScope {
                tab,
                conversation_id,
                node,
            } => {
                if matches!(tab, AssistantDockTab::Ask | AssistantDockTab::Check)
                    && node
                        .as_ref()
                        .is_none_or(|id| self.explorer.title(id).is_some())
                    && let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id)
                {
                    if thread.context_scope != node {
                        thread.explicit_notes = None;
                    }
                    thread.context_scope = node;
                    thread.selection_only = false;
                    thread.reference_menu = None;
                }
                Vec::new()
            }
            ProjectMessage::SetAssistantSelectionOnly {
                tab,
                conversation_id,
                enabled,
            } => {
                if matches!(tab, AssistantDockTab::Ask | AssistantDockTab::Check)
                    && let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id)
                {
                    thread.selection_only = enabled;
                    if enabled {
                        thread.context_scope = None;
                        thread.explicit_notes = None;
                    }
                }
                Vec::new()
            }
            ProjectMessage::SetAssistantNotes {
                conversation_id,
                choice,
            } => {
                if self.assistant_tab != AssistantDockTab::Ask {
                    return Vec::new();
                }
                let project_revision = self.project_revision();
                let tree_hash = self.assistant_note_tree_hash();
                let current = self
                    .editor
                    .pane(EditorPane::Primary)
                    .active_document()
                    .filter(|id| self.node_for_document(id).is_some())
                    .and_then(stable_id_bytes)
                    .map(parchmint_domain::DocumentId::from_bytes);
                if let Some(thread) =
                    self.assistant_thread_by_id_mut(AssistantDockTab::Ask, &conversation_id)
                    && thread.pending.is_none()
                    && (choice == AssistantNotesChoice::ByRequest
                        || (!thread.selection_only && !thread.draft.trim().is_empty()))
                {
                    let next = match choice {
                        AssistantNotesChoice::ByRequest => Some(None),
                        AssistantNotesChoice::CurrentDocument => {
                            current.zip(tree_hash).map(|(document, tree_hash)| {
                                Some(parchmint_ui_api::AssistantExplicitNotes::Document {
                                    document,
                                    project_revision,
                                    tree_hash,
                                })
                            })
                        }
                        AssistantNotesChoice::Project => tree_hash.map(|tree_hash| {
                            Some(parchmint_ui_api::AssistantExplicitNotes::Project {
                                project_revision,
                                tree_hash,
                            })
                        }),
                    };
                    if let Some(next) = next {
                        thread.explicit_notes = next;
                    }
                }
                Vec::new()
            }
            ProjectMessage::ToggleAssistantContextRule {
                tab,
                conversation_id,
                node,
                rule,
            } => {
                if tab == AssistantDockTab::Notes {
                    return Vec::new();
                }
                let available = self.explorer.title(&node).is_some();
                let Some(thread) = self.assistant_thread_by_id_mut(tab, &conversation_id) else {
                    return Vec::new();
                };
                thread.explicit_notes = None;
                let (selected, opposite) = match rule {
                    AssistantContextRule::Pinned => {
                        (&mut thread.pinned_context, &mut thread.excluded_context)
                    }
                    AssistantContextRule::Excluded => {
                        (&mut thread.excluded_context, &mut thread.pinned_context)
                    }
                };
                if !selected.remove(&node) && available {
                    opposite.remove(&node);
                    selected.insert(node);
                }
                thread.reference_menu = None;
                Vec::new()
            }
            ProjectMessage::BeginClearAssistant => {
                let tab = self.assistant_tab;
                self.assistant_thread_mut(tab).confirming_clear = true;
                Vec::new()
            }
            ProjectMessage::CancelClearAssistant => {
                let tab = self.assistant_tab;
                self.assistant_thread_mut(tab).confirming_clear = false;
                Vec::new()
            }
            ProjectMessage::ConfirmClearAssistant => {
                let tab = self.assistant_tab;
                let thread = self.assistant_thread_mut(tab);
                if thread.confirming_clear && thread.pending.is_none() {
                    thread.turns.clear();
                    thread.follow_latest();
                    thread.presentation_turn_limit = 20;
                    thread.prompt_history.clear();
                    thread.prompt_browse = None;
                    thread.expanded_context.clear();
                    thread.expanded_findings.clear();
                    thread.interrupted_prompts.clear();
                    thread.interrupted_modes.clear();
                    thread.note_proposal = None;
                    thread.edit_proposal = None;
                    thread.error = None;
                }
                thread.confirming_clear = false;
                Vec::new()
            }
            ProjectMessage::BeginResearchImport {
                conversation_id,
                turn: index,
            } => {
                if self
                    .assistant_thread(AssistantDockTab::Research)
                    .is_none_or(|thread| thread.id != conversation_id)
                {
                    return Vec::new();
                }
                if self.research_import().is_some() {
                    return Vec::new();
                }
                let Some(turn) = self
                    .assistant_thread(AssistantDockTab::Research)
                    .and_then(|thread| thread.turns.get(index))
                else {
                    return Vec::new();
                };
                if turn.result.response.text.trim().is_empty() {
                    return Vec::new();
                }
                let question = turn.question.clone();
                let answer = turn.result.response.text.clone();
                let sources = turn.result.response.web_citations.clone();
                let retrieved_at = turn
                    .result
                    .web_retrieved_at_unix_seconds
                    .unwrap_or_else(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs()
                    });
                let Some(destination) = self.research_destinations().into_iter().next() else {
                    return Vec::new();
                };
                self.assistant_thread_mut(AssistantDockTab::Research)
                    .research_import = Some(ResearchImportDraft {
                    nonce: research_import_nonce(),
                    title: assistant_topic_title(&question, &answer, None),
                    parent_id: destination.id.clone(),
                    question,
                    answer_editor: text_editor::Content::with_text(&answer),
                    answer,
                    sources,
                    form: ResearchImportForm::Summary,
                    retrieved_at,
                    manual_url: None,
                    original_source: 0,
                    pending: false,
                    uncertain: false,
                    error: None,
                    fresh_id_on_edit: false,
                });
                Vec::new()
            }
            ProjectMessage::BeginManualResearchImport => {
                if self.research_import().is_some() {
                    return Vec::new();
                }
                let Some(destination) = self.research_destinations().into_iter().next() else {
                    return Vec::new();
                };
                let retrieved_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                self.assistant_thread_mut(AssistantDockTab::Research)
                    .research_import = Some(ResearchImportDraft {
                    nonce: research_import_nonce(),
                    title: String::new(),
                    parent_id: destination.id,
                    question: "Manually added source".into(),
                    answer: String::new(),
                    answer_editor: text_editor::Content::new(),
                    sources: Vec::new(),
                    form: ResearchImportForm::SourceLink,
                    retrieved_at,
                    manual_url: Some(String::new()),
                    original_source: 0,
                    pending: false,
                    uncertain: false,
                    error: None,
                    fresh_id_on_edit: false,
                });
                Vec::new()
            }
            ProjectMessage::SetResearchSourceUrl(value) => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && !draft.uncertain
                    && draft.manual_url.is_some()
                {
                    draft.start_new_identity_if_edited(
                        draft.manual_url.as_deref() != Some(value.as_str()),
                    );
                    draft.manual_url = Some(value);
                }
                Vec::new()
            }
            ProjectMessage::EditResearchImportBody(action) => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && !draft.uncertain
                {
                    let edited = action.is_edit();
                    draft.start_new_identity_if_edited(edited);
                    draft.answer_editor.perform(action);
                    draft.answer = draft.answer_editor.text();
                    if edited {
                        for source in &mut draft.sources {
                            source.start_index = None;
                            source.end_index = None;
                        }
                    }
                }
                Vec::new()
            }
            ProjectMessage::SetResearchImportTitle(title) => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && !draft.uncertain
                {
                    draft.start_new_identity_if_edited(draft.title != title);
                    draft.title = title;
                }
                Vec::new()
            }
            ProjectMessage::SetResearchImportDestination(parent) => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && !draft.uncertain
                {
                    draft.start_new_identity_if_edited(draft.parent_id != parent);
                    draft.parent_id = parent;
                }
                Vec::new()
            }
            ProjectMessage::SetResearchImportForm(form) => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && !draft.uncertain
                    && !(draft.manual_url.is_some() && form == ResearchImportForm::Summary)
                {
                    draft.start_new_identity_if_edited(draft.form != form);
                    draft.form = form;
                }
                Vec::new()
            }
            ProjectMessage::SelectResearchOriginal(index) => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && !draft.uncertain
                    && index < draft.sources.len()
                {
                    draft.start_new_identity_if_edited(draft.original_source != index);
                    draft.original_source = index;
                }
                Vec::new()
            }
            ProjectMessage::ResumeResearchImport => {
                if let Some(draft) = self.research_import_mut()
                    && !draft.pending
                    && draft.uncertain
                {
                    draft.uncertain = false;
                    draft.fresh_id_on_edit = true;
                }
                Vec::new()
            }
            ProjectMessage::CancelResearchImport => {
                if self.research_import().is_some_and(|draft| !draft.pending) {
                    self.assistant_thread_mut(AssistantDockTab::Research)
                        .research_import = None;
                }
                Vec::new()
            }
            ProjectMessage::ConfirmResearchImport => {
                let Some(draft) = self.research_import_mut() else {
                    return Vec::new();
                };
                if draft.pending || draft.uncertain || draft.title.trim().is_empty() {
                    return Vec::new();
                }
                let mut sources = draft.sources.clone();
                if let Some(url) = draft.manual_url.as_deref() {
                    let url = url.trim();
                    if !url.starts_with("https://")
                        || parchmint_platform_api::ValidatedExternalIntent::browser_url(url)
                            .is_err()
                    {
                        return Vec::new();
                    }
                    sources.push(parchmint_assistant_api::WebCitation {
                        url: url.to_owned(),
                        title: draft.title.trim().to_owned(),
                        start_index: None,
                        end_index: None,
                    });
                }
                if sources.is_empty() && draft.form != ResearchImportForm::Summary {
                    return Vec::new();
                }
                if draft.form == ResearchImportForm::Original {
                    let Some(source) = sources.get(draft.original_source).cloned() else {
                        return Vec::new();
                    };
                    sources = vec![source];
                }
                draft.pending = true;
                draft.error = None;
                vec![ProjectEffect::ImportResearch {
                    nonce: draft.nonce,
                    parent_id: draft.parent_id.clone(),
                    title: draft.title.trim().to_owned(),
                    question: draft.question.clone(),
                    answer: draft.answer.clone(),
                    sources,
                    form: draft.form,
                    retrieved_at: draft.retrieved_at,
                }]
            }
            ProjectMessage::SubmitAssistant { .. }
            | ProjectMessage::CancelAssistant { .. }
            | ProjectMessage::RetryAssistantHistory => Vec::new(),
            ProjectMessage::SetAssistantProvider(provider) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                if self.assistant_settings.profile.provider != provider {
                    self.assistant_settings.key = AssistantSecretDraft::default();
                    match provider {
                        parchmint_preferences::AssistantProvider::OpenAi => {
                            self.assistant_settings.profile.model =
                                parchmint_preferences::AssistantPreferences::default().model;
                        }
                        parchmint_preferences::AssistantProvider::Anthropic => {
                            self.assistant_settings.profile.model =
                                parchmint_preferences::DEFAULT_ANTHROPIC_MODEL.to_owned();
                        }
                        // Compatible servers define their own model IDs. Keep
                        // the selection until their catalog supplies a choice.
                        parchmint_preferences::AssistantProvider::OpenAiCompatible => {}
                    }
                }
                if provider != parchmint_preferences::AssistantProvider::OpenAiCompatible
                    && !(provider == parchmint_preferences::AssistantProvider::OpenAi
                        && self.assistant_settings.profile.provider == provider
                        && self.assistant_settings.profile.authentication
                            == parchmint_preferences::AssistantAuthentication::ChatGptPlan)
                {
                    self.assistant_settings.profile.authentication =
                        parchmint_preferences::AssistantAuthentication::ApiKey;
                }
                self.assistant_settings.profile.provider = provider;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantModel(model) => {
                let catalog_matches = self.assistant_settings.models_profile.as_ref()
                    == Some(&self.assistant_settings.profile);
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.profile.model = model;
                if catalog_matches {
                    self.assistant_settings.models_profile =
                        Some(self.assistant_settings.profile.clone());
                    if let Some(index) = self
                        .assistant_settings
                        .models
                        .iter()
                        .position(|model| model == &self.assistant_settings.profile.model)
                    {
                        let selected = self.assistant_settings.models.remove(index);
                        self.assistant_settings.models.insert(0, selected);
                    }
                }
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantModelPickerOpen(_)
            | ProjectMessage::SetAssistantSettingsModelPickerOpen(_)
            | ProjectMessage::RefreshAssistantModels { .. }
            | ProjectMessage::ChooseAssistantModel(_) => Vec::new(),
            ProjectMessage::FilterAssistantModels(filter) => {
                self.assistant_settings.model_filter = filter.chars().take(256).collect();
                Vec::new()
            }
            ProjectMessage::SetAssistantEndpoint(endpoint) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                if self.assistant_settings.profile.endpoint != endpoint {
                    self.assistant_settings.key = AssistantSecretDraft::default();
                    self.assistant_settings.profile.compatible_streaming = false;
                }
                self.assistant_settings.profile.endpoint = endpoint;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantAuthentication(authentication) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.profile.authentication = authentication;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantFunctionTools(enabled) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.profile.compatible_function_tools = enabled;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantStreaming(enabled) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.profile.compatible_streaming = enabled;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantKey(key) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.key = key;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantSessionOnly(session_only) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.session_only = session_only;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::ToggleAssistantBudget => {
                self.assistant_settings.show_budget = !self.assistant_settings.show_budget;
                Vec::new()
            }
            ProjectMessage::ToggleAssistantSystemPrompt => {
                let settings = &mut self.assistant_settings;
                settings.show_system_prompt = !settings.show_system_prompt;
                if settings.show_system_prompt {
                    settings.sync_system_prompt_editor();
                } else {
                    settings.system_prompt_editor = None;
                }
                Vec::new()
            }
            ProjectMessage::SelectAssistantSystemPrompt(mode) => {
                if mode != parchmint_assistant_api::AssistantMode::Check {
                    self.assistant_settings.system_prompt_mode = mode;
                    self.assistant_settings.sync_system_prompt_editor();
                }
                Vec::new()
            }
            ProjectMessage::EditAssistantSystemPrompt(action) => {
                let settings = &mut self.assistant_settings;
                settings.sync_system_prompt_editor();
                if let Some(editor) = settings.system_prompt_editor.as_mut() {
                    let edited = action.is_edit();
                    editor.content.perform(action);
                    if edited {
                        let value = editor.content.text();
                        editor.source = Some(value.clone());
                        settings.set_system_prompt(Some(value));
                    }
                }
                Vec::new()
            }
            ProjectMessage::RestoreAssistantSystemPrompt => {
                let settings = &mut self.assistant_settings;
                settings.set_system_prompt(None);
                settings.system_prompt_editor = None;
                settings.sync_system_prompt_editor();
                Vec::new()
            }
            ProjectMessage::SetAssistantBudget(value) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.budget_draft = value;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantWarning(value) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.warning_draft = value;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::SetAssistantResetDay(value) => {
                self.assistant_settings.edit_generation =
                    self.assistant_settings.edit_generation.saturating_add(1);
                self.assistant_settings.reset_draft = value;
                self.assistant_settings.dirty = true;
                Vec::new()
            }
            ProjectMessage::BeginChatGptPlanConnection => {
                self.assistant_settings.pending_plan_account = None;
                self.assistant_settings.confirm_chatgpt = true;
                Vec::new()
            }
            ProjectMessage::BeginChatGptAccountConnection(key) => {
                if self
                    .assistant_settings
                    .saved_profile
                    .chatgpt_account_choices()
                    .iter()
                    .any(|account| account.key == key)
                {
                    self.assistant_settings.pending_plan_account = Some(key);
                    self.assistant_settings.confirm_chatgpt = true;
                }
                Vec::new()
            }
            ProjectMessage::DismissChatGptWelcome => {
                self.assistant_settings.plan_welcome = false;
                Vec::new()
            }
            ProjectMessage::RetryChatGptPlan => Vec::new(),
            ProjectMessage::CancelChatGptPlanConnection => {
                self.assistant_settings.confirm_chatgpt = false;
                Vec::new()
            }
            ProjectMessage::ConnectChatGptPlan | ProjectMessage::DisconnectChatGptPlan => {
                Vec::new()
            }
            ProjectMessage::SaveAssistantSettings | ProjectMessage::RemoveAssistantKey => {
                Vec::new()
            }
            ProjectMessage::OpenCommentDetails(thread_id) => {
                self.modal = Some(ProjectModal::CommentThread { thread_id });
                Vec::new()
            }
            ProjectMessage::NewDraft(pane) => {
                self.editor.new_scratch(pane);
                Vec::new()
            }
            ProjectMessage::FormatScratch { pane, id, command } => self
                .editor
                .format_scratch(&id, command)
                .then_some(ProjectEffect::CreateDraft {
                    pane,
                    scratch_id: id,
                })
                .into_iter()
                .collect(),
            ProjectMessage::EditScratch { pane, id, action } => self
                .editor
                .edit_scratch(&id, action)
                .then_some(ProjectEffect::CreateDraft {
                    pane,
                    scratch_id: id,
                })
                .into_iter()
                .collect(),
            ProjectMessage::SaveClosingDraft => {
                if let Some(ProjectModal::SaveBeforeClosing {
                    pane,
                    document_id,
                    node_id,
                    title,
                }) = self.modal.take()
                {
                    self.close_after_filing = Some((pane, document_id));
                    self.modal = Some(ProjectModal::FileDraft {
                        node_id,
                        title,
                        parent_id: stable_id_string(
                            ProjectSection::Manuscript.root_id().as_bytes(),
                        ),
                    });
                }
                Vec::new()
            }
            ProjectMessage::DiscardClosingDraft => {
                let Some(ProjectModal::SaveBeforeClosing { node_id, .. }) = self.modal.take()
                else {
                    return Vec::new();
                };
                vec![ProjectEffect::DiscardDraft(node_id)]
            }
            ProjectMessage::SetDraftTitle(value) => {
                if let Some(ProjectModal::FileDraft { title, .. }) = &mut self.modal {
                    *title = value;
                }
                Vec::new()
            }
            ProjectMessage::ToggleDraftFolder(id) => {
                if !self.draft_expanded.remove(&id) {
                    self.draft_expanded.insert(id);
                }
                Vec::new()
            }
            ProjectMessage::SetDraftParent(value) => {
                if self.draft_destinations().iter().any(|(id, _)| id == &value)
                    && let Some(ProjectModal::FileDraft { parent_id, .. }) = &mut self.modal
                {
                    *parent_id = value;
                }
                Vec::new()
            }
            ProjectMessage::ConfirmFileDraft => {
                let Some(ProjectModal::FileDraft {
                    node_id,
                    title,
                    parent_id,
                }) = &self.modal
                else {
                    return Vec::new();
                };
                if title.trim().is_empty()
                    || !self
                        .draft_destinations()
                        .iter()
                        .any(|(id, _)| id == parent_id)
                {
                    return Vec::new();
                }
                let effect = ProjectEffect::FileDraft {
                    node_id: node_id.clone(),
                    title: title.trim().to_owned(),
                    parent_id: parent_id.clone(),
                };
                self.modal = None;
                vec![effect]
            }
            ProjectMessage::ShowExplorer => {
                self.sidebar = SidebarSurface::Explorer;
                Vec::new()
            }
            ProjectMessage::ShowGlobalSearch => {
                self.sidebar = SidebarSurface::GlobalSearch;
                self.editor.update(EditorMessage::CloseLocalFind);
                Vec::new()
            }
            ProjectMessage::SelectHierarchy { node_id, gesture } => {
                self.explorer.select(&node_id, gesture);
                self.sync_selection_context();
                self.group_comment_effects()
            }
            ProjectMessage::SetCardsSection(section) => {
                if self.explorer.roots.contains(&section) {
                    self.cards_section = section;
                    self.cards_scroll_offset = 0.0;
                }
                Vec::new()
            }
            ProjectMessage::ToggleCardDetails(node_id) => {
                if self.explorer.row(&node_id).is_some()
                    && !self.card_details_expanded.remove(&node_id)
                {
                    self.card_details_expanded.insert(node_id);
                }
                Vec::new()
            }
            ProjectMessage::ToggleCardsExpanded(node_id) => {
                // Disclosure must always work: a stuck drag preview (e.g. a
                // release outside the window that never arrived) would
                // otherwise swallow the click and leave a stale insertion
                // outline behind. Toggling drops any in-flight drag first,
                // restoring its collapsed group.
                if let Some(drag) = self.pointer_drag.take() {
                    self.restore_drag_collapsed_group(&drag);
                }
                self.cards_drag_destination = None;
                self.drop_preview = None;
                // A closing row can unmount on its final frame before its
                // completion message is delivered. Never let that finished
                // timeline override the settled disclosure state on a later
                // click.
                if self
                    .cards_disclosures
                    .get(&node_id)
                    .is_some_and(|motion| !motion.active())
                {
                    self.cards_disclosures.remove(&node_id);
                }
                let was_expanded = self.cards_disclosures.get(&node_id).map_or_else(
                    || self.cards_expanded.contains(&node_id),
                    |motion| motion.visible(),
                );
                if crate::motion::enabled() {
                    self.cards_disclosures
                        .entry(node_id.clone())
                        .or_insert_with(|| crate::motion::Disclosure::new(was_expanded))
                        .set(!was_expanded);
                    // Pack the heading on the same timeline as the outgoing
                    // children; the disclosure keeps those rows mounted until
                    // their clipped exit finishes.
                    if was_expanded {
                        self.cards_expanded.remove(&node_id);
                    } else {
                        self.cards_expanded.insert(node_id);
                    }
                } else if was_expanded {
                    self.cards_expanded.remove(&node_id);
                    self.cards_disclosures.remove(&node_id);
                } else {
                    self.cards_expanded.insert(node_id.clone());
                    self.cards_disclosures.remove(&node_id);
                }
                self.cards_grid_cache.get_mut().take();
                Vec::new()
            }
            ProjectMessage::FinishCardsGroupDisclosure(node_id) => {
                if let Some(disclosure) = self.cards_disclosures.get(&node_id)
                    && !disclosure.active()
                {
                    if !disclosure.visible() {
                        self.cards_expanded.remove(&node_id);
                    }
                    self.cards_disclosures.remove(&node_id);
                    self.cards_grid_cache.get_mut().take();
                }
                Vec::new()
            }
            ProjectMessage::ToggleHierarchyExpanded(node_id) => {
                if let Some(drag) = self.pointer_drag.take() {
                    self.restore_drag_collapsed_group(&drag);
                }
                self.cards_drag_destination = None;
                self.explorer.toggle_expanded(&node_id);
                Vec::new()
            }
            ProjectMessage::SelectAndToggleHierarchyExpanded(node_id) => {
                // A group click is both structural disclosure and a selection
                // change. Explorer and Cards therefore keep Inspector context
                // synchronized even when the click collapses the group.
                self.explorer.select(&node_id, SelectionGesture::Replace);
                self.sync_selection_context();
                self.explorer.toggle_expanded(&node_id);
                self.group_comment_effects()
            }
            ProjectMessage::NavigateExplorer(navigation) => {
                if self.explorer.navigate_visible(navigation) {
                    self.sync_selection_context();
                }
                self.group_comment_effects()
            }
            ProjectMessage::SetExplorerViewport { offset, height } => {
                if offset.is_finite() {
                    self.explorer_scroll_offset = offset.max(0.0);
                }
                if height.is_finite() && height > 0.0 {
                    self.explorer_viewport_height = height;
                    self.explorer_viewport_measured = true;
                }
                Vec::new()
            }
            ProjectMessage::RequestCreateHierarchy { parent_id, kind } => {
                let can_contain_children =
                    self.explorer.nodes.get(&parent_id).is_some_and(|node| {
                        matches!(
                            node.kind,
                            HierarchyNodeKind::Root | HierarchyNodeKind::Group
                        )
                    });
                if !can_contain_children {
                    return Vec::new();
                }
                if self.pending_hierarchy_creation.is_some() {
                    return Vec::new();
                }
                self.pending_hierarchy_creation = Some(PendingHierarchyCreation {
                    parent_id,
                    kind,
                    title: None,
                    open_document: false,
                });
                self.mount_creation_draft();
                let title = if kind == HierarchyItemKind::Group {
                    "New Group"
                } else {
                    "Untitled"
                };
                self.hierarchy_rename = Some(HierarchyRename {
                    node_id: CREATION_DRAFT_ID.into(),
                    title: title.into(),
                });
                self.open_created_after_rename = Some(CREATION_DRAFT_ID.into());
                Vec::new()
            }
            ProjectMessage::DeleteSelection => {
                let selected = self.explorer.normalized_selected_ids();
                let node_ids = selected
                    .into_iter()
                    .filter(|node_id| {
                        self.explorer
                            .nodes
                            .get(*node_id)
                            .is_some_and(|node| node.kind != HierarchyNodeKind::Root)
                    })
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                (!node_ids.is_empty())
                    .then_some(ProjectEffect::DeleteHierarchy(node_ids))
                    .into_iter()
                    .collect()
            }
            ProjectMessage::PreviewHierarchyNode(node_id) => {
                self.open_hierarchy_node(node_id, None, true)
            }
            ProjectMessage::OpenHierarchyNode(node_id) => {
                self.open_hierarchy_node(node_id, None, false)
            }
            ProjectMessage::OpenAssistantPassage(source) => {
                if !self.assistant_source_is_current(&source) {
                    return Vec::new();
                }
                let Some(node) = self.node_for_document(&source.document_id) else {
                    return Vec::new();
                };
                let effects = self.open_hierarchy_node(node, None, false);
                if source.original.is_none()
                    && source.section != parchmint_assistant_api::ProjectSection::Notes
                    && source.anchor.is_some()
                {
                    vec![ProjectEffect::NavigateAssistantPassage {
                        source,
                        mount_generation: self.editor.pane(EditorPane::Primary).mount_generation(),
                        interaction_generation: 0,
                    }]
                } else {
                    effects
                }
            }
            ProjectMessage::OpenHierarchyNodeInCompanion(node_id) => {
                self.open_hierarchy_node(node_id, Some(EditorPane::Companion), false)
            }
            ProjectMessage::BeginHierarchyRename(node_id) => {
                let Some(node) = self.explorer.nodes.get(&node_id) else {
                    return Vec::new();
                };
                if node.kind == HierarchyNodeKind::Root {
                    return Vec::new();
                }
                self.hierarchy_context_menu = None;
                self.sidebar = SidebarSurface::Explorer;
                self.hierarchy_rename = Some(HierarchyRename {
                    node_id,
                    title: node.title.clone(),
                });
                Vec::new()
            }
            ProjectMessage::SetHierarchyRenameDraft(title) => {
                if let Some(rename) = self.hierarchy_rename.as_mut() {
                    rename.title = title;
                }
                Vec::new()
            }
            ProjectMessage::CommitHierarchyRename
            | ProjectMessage::CommitOutlineHierarchyRename => {
                let open_document = matches!(message, ProjectMessage::CommitHierarchyRename);
                let Some(rename) = self.hierarchy_rename.take() else {
                    return Vec::new();
                };
                if rename.node_id == CREATION_DRAFT_ID {
                    if rename.title.trim().is_empty() {
                        self.hierarchy_rename = Some(rename);
                        return Vec::new();
                    }
                    let Some(pending) = self.pending_hierarchy_creation.as_mut() else {
                        return Vec::new();
                    };
                    pending.title = Some(rename.title.trim().to_owned());
                    pending.open_document = open_document;
                    let effect = ProjectEffect::CreateHierarchy {
                        parent_id: pending.parent_id.clone(),
                        kind: pending.kind,
                        title: rename.title.trim().into(),
                    };
                    self.remove_creation_draft();
                    self.open_created_after_rename = None;
                    return vec![effect];
                }
                if !open_document {
                    self.outline_field = Some((rename.node_id.clone(), None));
                    self.ensure_synopsis_editor(&rename.node_id);
                }
                let open_created = self
                    .open_created_after_rename
                    .take()
                    .filter(|node_id| open_document && node_id == &rename.node_id);
                let title = rename.title.trim().to_owned();
                if title.is_empty()
                    || self
                        .explorer
                        .nodes
                        .get(&rename.node_id)
                        .is_none_or(|node| node.title == title)
                {
                    return open_created
                        .map(|id| self.open_hierarchy_node(id, None, false))
                        .unwrap_or_default();
                }
                self.explorer.rename(&rename.node_id, title.clone());
                let mut effects = vec![ProjectEffect::CommitNodeTitle {
                    node_id: rename.node_id,
                    title,
                }];
                if let Some(id) = open_created {
                    effects.extend(self.open_hierarchy_node(id, None, false));
                }
                effects
            }
            ProjectMessage::CancelHierarchyRename => {
                if self
                    .pending_hierarchy_creation
                    .as_ref()
                    .is_some_and(|p| p.title.is_none())
                {
                    self.remove_creation_draft();
                    self.pending_hierarchy_creation = None;
                }
                self.hierarchy_rename = None;
                self.open_created_after_rename = None;
                Vec::new()
            }
            ProjectMessage::BeginOutlineField { node_id, field_id } => {
                if self.explorer.nodes.contains_key(&node_id) {
                    self.outline_field = Some((node_id.clone(), field_id.clone()));
                    self.synopsis_editors.retain(|id, _| id == &node_id);
                    self.sync_metadata_editors();
                    if let Some(field) = field_id {
                        if let Some(editor) = self.metadata_editors.get_mut(&(node_id, field)) {
                            editor.perform(text_editor::Action::SelectAll);
                        }
                    } else if let Some(editor) = self.ensure_synopsis_editor(&node_id) {
                        editor.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
                    }
                }
                Vec::new()
            }
            ProjectMessage::EndOutlineField { node_id, field_id } => {
                if self.outline_field.as_ref() == Some(&(node_id, field_id)) {
                    self.outline_field = None;
                    self.synopsis_editors.clear();
                }
                Vec::new()
            }
            ProjectMessage::SetSynopsis { node_id, synopsis } => {
                self.explorer.set_synopsis(&node_id, synopsis.clone());
                self.replace_synopsis_editor(&node_id, &synopsis);
                self.synopsis_drafts
                    .insert(node_id.clone(), synopsis.clone());
                vec![ProjectEffect::CommitSynopsis { node_id, synopsis }]
            }
            ProjectMessage::EditSynopsis { node_id, action } => {
                let is_edit = action.is_edit();
                let Some(editor) = self.ensure_synopsis_editor(&node_id) else {
                    return Vec::new();
                };
                editor.perform(action);
                if !is_edit {
                    return Vec::new();
                }
                let synopsis = editor.text();
                self.explorer.set_synopsis(&node_id, synopsis.clone());
                self.synopsis_drafts
                    .insert(node_id.clone(), synopsis.clone());
                vec![ProjectEffect::CommitSynopsis { node_id, synopsis }]
            }
            ProjectMessage::EditMetadata {
                node_id,
                field_id,
                action,
            } => {
                let Some(editor) = self
                    .metadata_editors
                    .get_mut(&(node_id.clone(), field_id.clone()))
                else {
                    return Vec::new();
                };
                let edits = action.is_edit();
                editor.perform(action);
                if !edits {
                    return Vec::new();
                }
                let mut value = editor.text();
                if self
                    .settings
                    .metadata_definitions
                    .get(&field_id)
                    .is_some_and(|field| field.text_kind == MetadataFieldTextKind::SingleLine)
                    && value.contains(['\r', '\n'])
                {
                    value = value.replace(['\r', '\n'], " ");
                    *editor = text_editor::Content::with_text(&value);
                }
                self.update(ProjectMessage::SetMetadataValue {
                    node_id,
                    field_id,
                    value,
                })
            }
            ProjectMessage::SetMetadataValue {
                node_id,
                field_id,
                value,
            } => {
                if !self
                    .inspector()
                    .metadata_field_is_visible(&node_id, &field_id)
                {
                    return Vec::new();
                }
                if self
                    .metadata_values
                    .get(&(node_id.clone(), field_id.clone()))
                    .map(String::as_str)
                    .unwrap_or_default()
                    == value
                {
                    return Vec::new();
                }
                self.metadata_drafts
                    .insert((node_id.clone(), field_id.clone()), value.clone());
                self.metadata_values
                    .insert((node_id.clone(), field_id.clone()), value.clone());
                self.sync_metadata_editors();
                vec![ProjectEffect::CommitMetadataValue {
                    node_id,
                    field_id,
                    value,
                }]
            }
            ProjectMessage::SetMetadataApplicability {
                field_id,
                applies_to_documents,
            } => {
                let Some(field) = self.settings.metadata_definitions.get_mut(&field_id) else {
                    return Vec::new();
                };
                let previous = field.applicability;
                field.applicability = match (field.applicability, applies_to_documents) {
                    (MetadataFieldApplicability::GroupsAndDocuments, false) => {
                        MetadataFieldApplicability::Groups
                    }
                    (MetadataFieldApplicability::Groups, true)
                    | (MetadataFieldApplicability::Documents, true) => {
                        MetadataFieldApplicability::GroupsAndDocuments
                    }
                    // A definition must target Groups, Documents, or both.
                    (MetadataFieldApplicability::Documents, false) => field.applicability,
                    (current, _) => current,
                };
                (field.applicability != previous)
                    .then(|| self.metadata_effect(&field_id))
                    .flatten()
                    .into_iter()
                    .collect()
            }
            ProjectMessage::SelectMetadataField(field_id) => {
                if self.settings.metadata_definitions.contains_key(&field_id) {
                    self.settings.selected_detail = Some(SettingsDetail::MetadataField(field_id));
                }
                Vec::new()
            }
            ProjectMessage::CreateMetadataField => {
                self.settings.new_metadata_field = Some(MetadataDefinition {
                    label: String::new(),
                    description: None,
                    applicability: MetadataFieldApplicability::Documents,
                    text_kind: MetadataFieldTextKind::SingleLine,
                    default_value: None,
                    visible_on_cards: false,
                });
                self.settings.selected_detail = Some(SettingsDetail::NewMetadataField);
                Vec::new()
            }
            ProjectMessage::SetNewMetadataFieldLabel(label) => {
                if let Some(field) = self.settings.new_metadata_field.as_mut() {
                    field.label = label;
                }
                Vec::new()
            }
            ProjectMessage::CommitNewMetadataField => {
                let Some(mut field) = self.settings.new_metadata_field.take() else {
                    return Vec::new();
                };
                let label = field.label.trim();
                if label.is_empty() {
                    self.settings.new_metadata_field = Some(field);
                    return Vec::new();
                }
                field.label = label.to_owned();
                let id = self.new_metadata_field_id();
                self.settings.metadata_order.push(id.clone());
                self.settings.metadata_definitions.insert(id.clone(), field);
                self.settings.selected_detail = Some(SettingsDetail::MetadataField(id.clone()));
                self.metadata_effect(&id).into_iter().collect()
            }
            ProjectMessage::CancelNewMetadataField => {
                self.settings.new_metadata_field = None;
                if self.settings.selected_detail == Some(SettingsDetail::NewMetadataField) {
                    self.settings.selected_detail = None;
                }
                Vec::new()
            }
            ProjectMessage::UpdateMetadataField {
                field_id,
                label,
                description,
                applicability,
                text_kind,
                default_value,
                visible_on_cards,
            } => {
                if label.trim().is_empty()
                    || (text_kind == MetadataFieldTextKind::SingleLine
                        && default_value
                            .as_deref()
                            .is_some_and(|value| value.contains(['\r', '\n'])))
                {
                    return Vec::new();
                }
                let Some(field) = self.settings.metadata_definitions.get_mut(&field_id) else {
                    return Vec::new();
                };
                field.label = label;
                field.description = description.filter(|value| !value.trim().is_empty());
                field.applicability = applicability;
                field.text_kind = text_kind;
                field.default_value = default_value;
                field.visible_on_cards = visible_on_cards;
                self.metadata_effect(&field_id).into_iter().collect()
            }
            ProjectMessage::ReorderMetadataField {
                field_id,
                target_index,
            } => {
                let Some(index) = self
                    .settings
                    .metadata_order
                    .iter()
                    .position(|candidate| *candidate == field_id)
                else {
                    return Vec::new();
                };
                let field = self.settings.metadata_order.remove(index);
                let target = target_index.min(self.settings.metadata_order.len());
                if index == target {
                    self.settings.metadata_order.insert(index, field);
                    return Vec::new();
                }
                self.settings.metadata_order.insert(target, field);
                vec![ProjectEffect::ReorderMetadataField {
                    field_id,
                    target_index,
                }]
            }
            ProjectMessage::BeginMetadataFieldDrag(field_id) => {
                if self.settings.metadata_definitions.contains_key(&field_id) {
                    self.settings.metadata_drag_source = Some(field_id);
                    self.settings.metadata_drag_target = None;
                }
                Vec::new()
            }
            ProjectMessage::SetMetadataFieldDragTarget(target) => {
                if self.settings.metadata_drag_source.is_some()
                    && let Some((target_index, visible_on_cards)) = target
                {
                    self.settings.metadata_drag_target = Some((
                        target_index.min(self.settings.metadata_order.len()),
                        visible_on_cards,
                    ));
                }
                Vec::new()
            }
            ProjectMessage::CommitMetadataFieldDrag => {
                let source = self.settings.metadata_drag_source.take();
                let target = self.settings.metadata_drag_target.take();
                match (source, target) {
                    (Some(field_id), Some((target_index, visible_on_cards)))
                        if self.settings.metadata_definitions.contains_key(&field_id) =>
                    {
                        let source_index = self
                            .settings
                            .metadata_order
                            .iter()
                            .position(|candidate| candidate == &field_id)
                            .expect("dragged metadata field exists in its order");
                        let target_index =
                            target_index.saturating_sub(usize::from(source_index < target_index));
                        let mut effects = self.update(ProjectMessage::ReorderMetadataField {
                            field_id: field_id.clone(),
                            target_index,
                        });
                        if let Some(field) = self.settings.metadata_definitions.get_mut(&field_id)
                            && field.visible_on_cards != visible_on_cards
                        {
                            field.visible_on_cards = visible_on_cards;
                            if let Some(effect) = self.metadata_effect(&field_id) {
                                effects.push(effect);
                            }
                        }
                        effects
                    }
                    _ => Vec::new(),
                }
            }
            ProjectMessage::CancelMetadataFieldDrag => {
                self.settings.metadata_drag_source = None;
                self.settings.metadata_drag_target = None;
                Vec::new()
            }
            ProjectMessage::RequestDeleteMetadataField(field_id) => {
                if self.settings.metadata_definitions.contains_key(&field_id) {
                    self.modal = Some(ProjectModal::DeleteMetadataField { field_id });
                }
                Vec::new()
            }
            ProjectMessage::ConfirmDeleteMetadataField => {
                let Some(ProjectModal::DeleteMetadataField { field_id }) = self.modal.take() else {
                    return Vec::new();
                };
                self.settings.metadata_definitions.remove(&field_id);
                self.settings
                    .metadata_order
                    .retain(|candidate| candidate != &field_id);
                if self.settings_baseline.is_none() {
                    self.metadata_values
                        .retain(|(_, candidate), _| candidate != &field_id);
                    self.metadata_drafts
                        .retain(|(_, candidate), _| candidate != &field_id);
                    self.metadata_editors
                        .retain(|(_, candidate), _| candidate != &field_id);
                }
                vec![ProjectEffect::DeleteMetadataField(field_id)]
            }
            ProjectMessage::SelectStyle(style_id) => {
                if self.settings.style_definitions.contains_key(&style_id) {
                    self.settings.selected_detail = Some(SettingsDetail::Style(style_id));
                }
                Vec::new()
            }
            ProjectMessage::CreateStyle => {
                let (id, domain_id) = self.new_style_id();
                let definition = StyleDefinition::custom(domain_id, "New style");
                self.settings.style_order.push(id.clone());
                self.settings
                    .style_definitions
                    .insert(id.clone(), definition.clone());
                self.settings.selected_detail = Some(SettingsDetail::Style(id));
                vec![ProjectEffect::UpsertStyle(definition)]
            }
            ProjectMessage::RenameStyle {
                style_id,
                display_name,
            } => {
                if display_name.trim().is_empty() {
                    return Vec::new();
                }
                let Some(definition) = self.settings.style_definitions.get_mut(&style_id) else {
                    return Vec::new();
                };
                definition.display_name = display_name;
                vec![ProjectEffect::UpsertStyle(definition.clone())]
            }
            ProjectMessage::SetStyleInheritance { style_id, inherits } => {
                let parent = inherits
                    .as_ref()
                    .and_then(|id| self.settings.style_definitions.get(id));
                let Some(definition) = self.settings.style_definitions.get(&style_id).cloned()
                else {
                    return Vec::new();
                };
                if inherits.as_ref().is_some_and(|id| id == &style_id)
                    || (inherits.is_some() && parent.is_none())
                    || self.style_would_cycle(&style_id, inherits.as_deref())
                {
                    return Vec::new();
                }
                let mut definition = definition;
                definition.inherits = parent.map(|style| style.id);
                self.settings
                    .style_definitions
                    .insert(style_id, definition.clone());
                vec![ProjectEffect::UpsertStyle(definition)]
            }
            ProjectMessage::SetStyleProperties {
                style_id,
                properties,
            } => {
                if !style_properties_are_finite(&properties) {
                    return Vec::new();
                }
                let Some(definition) = self.settings.style_definitions.get_mut(&style_id) else {
                    return Vec::new();
                };
                definition.properties = properties;
                vec![ProjectEffect::UpsertStyle(definition.clone())]
            }
            ProjectMessage::EditStyleProperty {
                style_id,
                property,
                value,
            } => {
                if self.settings.style_definitions.contains_key(&style_id) {
                    self.settings
                        .style_property_drafts
                        .insert((style_id, property), value);
                }
                Vec::new()
            }
            ProjectMessage::SetStyleProperty {
                style_id,
                property,
                value,
            } => {
                let Some(definition) = self.settings.style_definitions.get_mut(&style_id) else {
                    return Vec::new();
                };
                let previous = definition.properties.clone();
                if !set_style_property(&mut definition.properties, property, &value) {
                    definition.properties = previous;
                    self.modal = Some(ProjectModal::Error {
                        title: "Check the style value".into(),
                        detail: format!("Enter a valid value for {}.", property.label()),
                    });
                    return Vec::new();
                }
                self.settings
                    .style_property_drafts
                    .remove(&(style_id, property));
                if definition.properties == previous {
                    return Vec::new();
                }
                vec![ProjectEffect::UpsertStyle(definition.clone())]
            }
            ProjectMessage::ResetStyle(style_id) => {
                let Some(style) = self.settings.style_definitions.get(&style_id) else {
                    return Vec::new();
                };
                let Some(default) = parchmint_domain::StyleCatalog::default()
                    .get(style.id)
                    .cloned()
                else {
                    return Vec::new();
                };
                self.settings
                    .style_definitions
                    .insert(style_id.clone(), default.clone());
                self.settings
                    .style_property_drafts
                    .retain(|(id, _), _| id != &style_id);
                vec![ProjectEffect::UpsertStyle(default)]
            }
            ProjectMessage::RequestDeleteStyle(style_id) => {
                if self
                    .settings
                    .style_definitions
                    .get(&style_id)
                    .is_some_and(|style| !style.role.is_reserved())
                {
                    self.modal = Some(ProjectModal::DeleteStyle { style_id });
                }
                Vec::new()
            }
            ProjectMessage::ConfirmDeleteStyle => {
                let Some(ProjectModal::DeleteStyle { style_id }) = self.modal.take() else {
                    return Vec::new();
                };
                let can_delete =
                    self.settings
                        .style_definitions
                        .get(&style_id)
                        .is_some_and(|style| {
                            !style.role.is_reserved()
                                && !self
                                    .settings
                                    .style_definitions
                                    .values()
                                    .any(|candidate| candidate.inherits == Some(style.id))
                        });
                if !can_delete {
                    return Vec::new();
                }
                self.settings.style_definitions.remove(&style_id);
                self.settings.style_order.retain(|id| id != &style_id);
                if self.settings.selected_detail == Some(SettingsDetail::Style(style_id.clone())) {
                    self.settings.selected_detail = None;
                }
                vec![ProjectEffect::DeleteStyle(style_id)]
            }
            ProjectMessage::ActivateCard(document_id) => self.activate_card(document_id),
            ProjectMessage::SetCardsScroll(offset) => {
                if offset.is_finite() {
                    self.cards_scroll_offset = offset.max(0.0);
                }
                Vec::new()
            }
            ProjectMessage::BeginCardDrag {
                source_id,
                grab_offset,
                width,
            } => {
                let effects = self.update(ProjectMessage::BeginHierarchyDrag {
                    source_id: source_id.clone(),
                    gesture: SelectionGesture::Replace,
                });
                if let Some(drag) = self.pointer_drag.as_mut() {
                    drag.grab_offset = Point::new(
                        grab_offset.x().min(width - 12.0).max(12.0),
                        grab_offset.y().min(80.0),
                    );
                    drag.card_width = width;
                    drag.from_card = true;
                    // Dragging a group collapses it so the whole subtree
                    // travels as one card; the drop restores the old state.
                    if self
                        .explorer
                        .nodes
                        .get(&source_id)
                        .is_some_and(|node| node.kind == HierarchyNodeKind::Group)
                    {
                        if self.cards_expanded.remove(&source_id) {
                            drag.collapsed_cards_group = Some(source_id.clone());
                        }
                        self.cards_grid_cache.get_mut().take();
                        self.cards_word_counts_cache.get_mut().take();
                    }
                }
                if let Some(drag) = self.pointer_drag.as_mut() {
                    drag.surface = Some(HierarchySurface::Cards);
                }
                let vacancy = self.projected_card_vacancy();
                if let Some(drag) = self.pointer_drag.as_mut() {
                    drag.preview = vacancy;
                }
                effects
            }
            ProjectMessage::BeginHierarchyDrag { source_id, gesture } => {
                for (id, disclosure) in std::mem::take(&mut self.cards_disclosures) {
                    if !disclosure.visible() {
                        self.cards_expanded.remove(&id);
                    }
                }
                self.cards_grid_cache.get_mut().take();
                if let Some(previous) = self.pointer_drag.take() {
                    self.restore_drag_collapsed_group(&previous);
                }
                let selected_before = self.explorer.selected.clone();
                let anchor_before = self.explorer.selection_anchor.clone();

                if !self.explorer.nodes.contains_key(&source_id) {
                    return Vec::new();
                }
                if !self.explorer.selected.contains(&source_id)
                    || gesture != SelectionGesture::Replace
                {
                    self.explorer.select(&source_id, gesture);
                    self.sync_selection_context();
                }
                if self
                    .explorer
                    .nodes
                    .get(&source_id)
                    .is_some_and(|node| node.kind != HierarchyNodeKind::Root)
                {
                    // Explorer-scope drags collapse an expanded source group
                    // the same way card drags collapse the Overview scope.
                    let is_group = self
                        .explorer
                        .nodes
                        .get(&source_id)
                        .is_some_and(|node| node.kind == HierarchyNodeKind::Group);
                    let collapsed_explorer_group = (is_group
                        && self.explorer.expanded.remove(&source_id))
                    .then(|| source_id.clone());
                    let collapsed_cards_group = (is_group
                        && self.cards_expanded.remove(&source_id))
                    .then(|| source_id.clone());
                    if is_group {
                        self.cards_grid_cache.get_mut().take();
                        self.cards_word_counts_cache.get_mut().take();
                    }
                    self.pointer_drag = Some(HierarchyPointerDrag {
                        source_id,
                        destination: None,
                        surface: None,
                        preview: None,
                        selected_before,
                        anchor_before,
                        grab_offset: Point::new(20.0, 20.0),
                        card_width: 320.0,
                        from_card: false,
                        collapsed_cards_group,
                        collapsed_explorer_group,
                    });
                    self.cards_drag_destination = None;
                    self.hierarchy_context_menu = None;
                }
                Vec::new()
            }
            ProjectMessage::PreviewHierarchyDrop {
                surface,
                destination,
            } => {
                match self.pointer_drag.as_ref() {
                    Some(drag)
                        if drag.surface == Some(surface) && drag.destination == destination =>
                    {
                        return Vec::new();
                    }
                    Some(_) => {}
                    None => return Vec::new(),
                };
                self.cards_grid_cache.get_mut().take();
                self.cards_word_counts_cache.get_mut().take();
                let (preview, effective_dest) = if surface == HierarchySurface::Cards {
                    match destination
                        .as_ref()
                        .and_then(|d| self.projected_drop(d).map(|p| (p, d.clone())))
                    {
                        Some((p, d)) => (Some(p), Some(d)),
                        None => (self.projected_card_vacancy(), None),
                    }
                } else {
                    (None, destination.clone())
                };
                if let Some(drag) = self.pointer_drag.as_mut() {
                    drag.surface = Some(surface);
                    drag.preview = preview;
                    drag.destination = effective_dest.clone();
                    self.cards_drag_destination = effective_dest;
                }
                Vec::new()
            }
            ProjectMessage::LeaveHierarchySurface(surface) => {
                if let Some(drag) = self.pointer_drag.as_mut()
                    && drag.surface == Some(surface)
                {
                    drag.surface = None;
                    drag.preview = None;
                    drag.destination = None;
                    self.cards_drag_destination = None;
                }
                Vec::new()
            }
            ProjectMessage::SetDragDestination(destination) => {
                if let Some(drag) = self.pointer_drag.as_mut()
                    && self.explorer.nodes.contains_key(&drag.source_id)
                {
                    self.cards_drag_destination = destination.clone();
                    drag.destination = destination;
                    drag.surface = None;
                    drag.preview = None;
                }
                Vec::new()
            }
            ProjectMessage::ClearDragDestination(destination) => {
                if let Some(drag) = self.pointer_drag.as_mut()
                    && drag.destination.as_ref() == Some(&destination)
                {
                    self.cards_drag_destination = None;
                    drag.destination = None;
                    drag.surface = None;
                    drag.preview = None;
                }
                Vec::new()
            }
            ProjectMessage::CommitHierarchyDrag => {
                let drag = self.pointer_drag.take();
                self.cards_drag_destination = None;
                self.drop_preview = None;
                let Some(destination) = drag.as_ref().and_then(|drag| drag.destination.clone())
                else {
                    if let Some(drag) = &drag {
                        self.restore_drag_selection(drag);
                        self.restore_drag_collapsed_group(drag);
                    }
                    return Vec::new();
                };
                let drag = drag.expect("destination checked");
                if drag
                    .preview
                    .as_ref()
                    .is_some_and(|preview| !self.preview_changes_hierarchy(preview))
                {
                    self.restore_drag_selection(&drag);
                    self.restore_drag_collapsed_group(&drag);
                    return Vec::new();
                }
                let effects = self.drop_hierarchy(drag.source_id.clone(), destination);
                if effects.is_empty() {
                    self.restore_drag_selection(&drag);
                }
                if !effects.is_empty() {
                    if let Some(preview) = &drag.preview {
                        self.cards_expanded.clone_from(&preview.expanded);
                    }
                    // The retained preview keeps showing the collapsed travel
                    // layout otherwise, so patch the restored group into it.
                    let mut retained = drag.preview.clone();
                    if let Some(id) = drag.collapsed_cards_group.as_deref()
                        && let Some(preview) = retained.as_mut()
                    {
                        preview.expanded.insert(id.to_owned());
                    }
                    self.drop_preview = retained;
                }
                self.restore_drag_collapsed_group(&drag);
                effects
            }
            ProjectMessage::CancelHierarchyDrag => {
                if let Some(drag) = self.pointer_drag.take() {
                    self.restore_drag_selection(&drag);
                    self.restore_drag_collapsed_group(&drag);
                    self.drop_preview = None;
                }
                self.cards_drag_destination = None;
                Vec::new()
            }
            ProjectMessage::OpenCommentContextMenu {
                thread_id,
                resolved,
                point,
            } => {
                self.hierarchy_context_menu = None;
                self.tab_context = None;
                self.comment_context = Some((thread_id, resolved, point));
                Vec::new()
            }
            ProjectMessage::OpenTabContextMenu {
                pane,
                document_id,
                point,
            } => {
                self.comment_context = None;
                self.hierarchy_context_menu = None;
                self.tab_context = Some((pane, document_id, point));
                Vec::new()
            }
            ProjectMessage::OpenHierarchyContextMenu { node_id, point } => {
                self.comment_context = None;
                self.tab_context = None;
                if self.explorer.nodes.contains_key(&node_id) {
                    self.explorer.select(&node_id, SelectionGesture::Replace);
                    self.sync_selection_context();
                    self.hierarchy_context_menu = Some(node_id);
                    self.hierarchy_context_point = point;
                    if let Some(drag) = self.pointer_drag.take() {
                        self.restore_drag_collapsed_group(&drag);
                    }
                    self.cards_drag_destination = None;
                }
                Vec::new()
            }
            ProjectMessage::CloseHierarchyContextMenu => {
                self.comment_context = None;
                self.tab_context = None;
                self.hierarchy_context_menu = None;
                Vec::new()
            }
            ProjectMessage::DropHierarchy {
                source_id,
                destination,
            } => self.drop_hierarchy(source_id, destination),
            ProjectMessage::CopySelection => {
                let selected = self.explorer.normalized_selected_ids();
                if selected.iter().any(|id| {
                    self.explorer
                        .nodes
                        .get(*id)
                        .is_none_or(|node| node.kind == HierarchyNodeKind::Root)
                }) {
                    return Vec::new();
                }
                let node_ids = selected.into_iter().map(str::to_owned).collect::<Vec<_>>();
                if !node_ids.is_empty() {
                    self.explorer.cancel_cut();
                    self.tree_clipboard = Some(TreeClipboard {
                        session: self.session,
                        kind: TreeClipboardKind::Copy,
                        node_ids,
                    });
                }
                Vec::new()
            }
            ProjectMessage::CutSelection => {
                if self.explorer.mark_cut() {
                    self.tree_clipboard = Some(TreeClipboard {
                        session: self.session,
                        kind: TreeClipboardKind::Cut,
                        node_ids: self
                            .explorer
                            .preorder_ids()
                            .into_iter()
                            .filter(|id| self.explorer.cut_pending.contains(*id))
                            .map(str::to_owned)
                            .collect(),
                    });
                }
                Vec::new()
            }
            ProjectMessage::CancelCut => {
                self.explorer.cancel_cut();
                if self.tree_clipboard_kind() == Some(TreeClipboardKind::Cut) {
                    self.tree_clipboard = None;
                }
                Vec::new()
            }
            ProjectMessage::UndoProject => vec![ProjectEffect::UndoProject],
            ProjectMessage::RedoProject => vec![ProjectEffect::RedoProject],
            ProjectMessage::PasteSelection { destination } => {
                let Some(clipboard) = self
                    .tree_clipboard
                    .as_ref()
                    .filter(|clipboard| clipboard.session == self.session)
                else {
                    return Vec::new();
                };
                match clipboard.kind {
                    TreeClipboardKind::Copy => vec![ProjectEffect::PasteCopiedSubtrees {
                        node_ids: clipboard.node_ids.clone(),
                        destination,
                    }],
                    TreeClipboardKind::Cut => vec![ProjectEffect::PasteCutSubtrees {
                        node_ids: clipboard.node_ids.clone(),
                        destination,
                    }],
                }
            }
            ProjectMessage::SetGlobalSearchQuery(query) => {
                self.global_search.query = query;
                self.global_search.begin_query();
                self.replacement_preview.close();
                vec![self.search_effect()]
            }
            ProjectMessage::SetGlobalSearchScroll(offset) => {
                if offset.is_finite() {
                    self.global_search.scroll_offset = offset.max(0.0);
                }
                Vec::new()
            }
            ProjectMessage::ToggleSearchDocument(id) => {
                let visible = !self.global_search.is_collapsed(&id);
                if crate::motion::enabled() {
                    self.global_search
                        .disclosures
                        .entry(id.clone())
                        .or_insert_with(|| crate::motion::Disclosure::new(visible))
                        .set(!visible);
                    self.global_search.collapsed.remove(&id);
                } else if visible {
                    self.global_search.collapsed.insert(id);
                } else {
                    self.global_search.collapsed.remove(&id);
                }
                Vec::new()
            }
            ProjectMessage::FinishSearchResultsExit => {
                if self
                    .global_search
                    .outgoing
                    .as_ref()
                    .is_some_and(|(_, motion)| !motion.active())
                {
                    self.global_search.outgoing = None;
                }
                Vec::new()
            }
            ProjectMessage::FinishSearchDisclosure(id) => {
                if let Some(motion) = self.global_search.disclosures.get(&id)
                    && !motion.active()
                {
                    if !motion.visible() {
                        self.global_search.collapsed.insert(id.clone());
                    }
                    self.global_search.disclosures.remove(&id);
                }
                Vec::new()
            }
            ProjectMessage::ToggleGlobalReplace => {
                self.global_search.replace_visible = !self.global_search.replace_visible;
                Vec::new()
            }
            ProjectMessage::SetGlobalReplacement(replacement) => {
                self.global_search.replacement = replacement;
                if self.replacement_preview.open {
                    self.replacement_preview.validation = ReplacementPreviewValidation::Draft;
                }
                Vec::new()
            }
            ProjectMessage::SetGlobalSearchOptions {
                case_sensitive,
                whole_word,
            } => {
                self.global_search.case_sensitive = case_sensitive;
                self.global_search.whole_word = whole_word;
                self.global_search.begin_query();
                self.replacement_preview.close();
                vec![self.search_effect()]
            }
            ProjectMessage::NavigateGlobalSearchResult(match_id) => {
                self.global_search.active_match_id = Some(match_id.clone());
                vec![ProjectEffect::NavigateSearchResult {
                    match_id,
                    revalidate_revision: true,
                }]
            }
            ProjectMessage::OpenReplacementPreview => {
                if !self.global_search.complete || self.global_search.results.is_empty() {
                    self.replacement_preview.open = true;
                    self.replacement_preview.mark_failed(
                        "Wait for the project search to finish and return at least one match."
                            .to_owned(),
                    );
                    return Vec::new();
                }
                self.replacement_preview.open = true;
                if !self.replacement_preview.nodes.is_empty()
                    && self.replacement_preview.captured_query_generation
                        == self.global_search.query_generation
                    && self.replacement_preview.captured_project_revision == self.project_revision
                {
                    self.replacement_preview.validation = ReplacementPreviewValidation::Validating;
                } else {
                    self.replacement_preview.prepare(
                        &self.global_search.results,
                        self.project_revision,
                        self.global_search.query_generation,
                    );
                }
                vec![ProjectEffect::BuildReplacementPreview {
                    query_generation: self.global_search.query_generation,
                    captured_project_revision: self.project_revision,
                    replacement: self.global_search.replacement.clone(),
                }]
            }
            ProjectMessage::SetReplacementIncluded { node_id, included } => {
                self.replacement_preview.set_included(&node_id, included);
                Vec::new()
            }
            ProjectMessage::CloseReplacementPreview => {
                self.replacement_preview.close();
                Vec::new()
            }
            ProjectMessage::ApplyReplacement => {
                if !self.replacement_preview.can_apply(self.project_revision) {
                    return Vec::new();
                }
                vec![ProjectEffect::ApplyGlobalReplacement {
                    captured_project_revision: self.replacement_preview.captured_project_revision,
                    included_match_ids: self
                        .replacement_preview
                        .included_match_ids()
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    replacement: self.global_search.replacement.clone(),
                }]
            }
            ProjectMessage::ToggleHistorySection(id) => {
                if !self.history.collapsed_sections.remove(&id) {
                    self.history.collapsed_sections.insert(id);
                }
                Vec::new()
            }
            ProjectMessage::SetHistoryGroupFilter(group) => {
                self.update(ProjectMessage::SetHistoryDocumentFilter(None));
                self.history.group_filter = Some(group);
                Vec::new()
            }
            ProjectMessage::SetHistoryDocumentFilter(document_id) => {
                self.history.group_filter = None;
                if self.history.active_document_filter == document_id {
                    return Vec::new();
                }
                // A cleared selection must stay clear when the old filter's
                // list or comparison finishes loading (including failures).
                self.pending.retain(|task, _| {
                    !matches!(
                        task,
                        ProjectTask::LoadHistory | ProjectTask::PreviewHistory { .. }
                    )
                });
                self.history.active_document_filter = document_id;
                self.history.checkpoints.clear();
                self.history.invalidate_timeline_layout();
                self.history.selected_checkpoint_id = None;
                self.history.preview = None;
                self.history.current_document = None;
                self.history.comparison = None;
                self.history.next_cursor = None;
                self.history.loading_more = false;
                self.history.error = None;
                self.history.scroll_offset = 0.0;
                Vec::new()
            }
            ProjectMessage::SetHistoryScroll(offset) => {
                if offset.is_finite() {
                    self.history.scroll_offset = offset.max(0.0);
                }
                Vec::new()
            }
            ProjectMessage::SelectHistoryCheckpoint(ref checkpoint_id)
            | ProjectMessage::SelectHistoryOriginal(ref checkpoint_id) => {
                let original = matches!(message, ProjectMessage::SelectHistoryOriginal(_));
                if !original
                    && !self
                        .history
                        .visible_checkpoints()
                        .any(|checkpoint| &checkpoint.checkpoint_id == checkpoint_id)
                {
                    return Vec::new();
                }
                self.history.selected_original = original;
                self.history.selected_checkpoint_id = Some(checkpoint_id.clone());
                self.history.preview = None;
                self.history.current_document = None;
                self.history.comparison = None;
                self.history.error = None;
                vec![ProjectEffect::PreviewHistory(checkpoint_id.clone())]
            }
            ProjectMessage::SetNamedSnapshotDraft(value) => {
                if self.history.creating_named_snapshot {
                    return Vec::new();
                }
                self.history.named_snapshot_draft = value;
                self.history.error = None;
                Vec::new()
            }
            ProjectMessage::RequestNamedSnapshot(name) => {
                if self.history.creating_named_snapshot {
                    return Vec::new();
                }
                let name = name.trim().to_owned();
                if name.is_empty() {
                    self.history.error = Some("A milestone name is required.".to_owned());
                    return Vec::new();
                }
                self.history.named_snapshot_draft = name.clone();
                self.history.creating_named_snapshot = true;
                self.history.error = None;
                vec![ProjectEffect::CreateNamedSnapshot(name)]
            }
            ProjectMessage::RequestHistoryRestore { checkpoint_id } => {
                let scope = match self.history.active_document_filter() {
                    Some(document_id) => {
                        if !self.can_restore_history_document(&checkpoint_id) {
                            return Vec::new();
                        }
                        HistoryRestoreScope::Document {
                            document_id: document_id.to_owned(),
                        }
                    }
                    None => HistoryRestoreScope::EntireProject,
                };
                let (checkpoint_label, affected_summary) = self
                    .history
                    .checkpoints
                    .iter()
                    .find(|checkpoint| checkpoint.checkpoint_id == checkpoint_id)
                    .map(|checkpoint| (checkpoint.label(), checkpoint.affected_summary()))
                    .unwrap_or_else(|| {
                        (
                            "Selected checkpoint".to_owned(),
                            "Unknown changes".to_owned(),
                        )
                    });
                self.modal = Some(ProjectModal::HistoryRestore {
                    checkpoint_id,
                    checkpoint_label,
                    affected_summary: match &scope {
                        HistoryRestoreScope::EntireProject => affected_summary,
                        HistoryRestoreScope::Document { .. } => self.history_scope_label(),
                    },
                    scope,
                });
                Vec::new()
            }
            ProjectMessage::ConfirmHistoryRestore => {
                let Some(ProjectModal::HistoryRestore {
                    checkpoint_id,
                    scope,
                    ..
                }) = self.modal.clone()
                else {
                    return Vec::new();
                };
                self.modal = Some(ProjectModal::HistoryRestoring {
                    scope: scope.clone(),
                });
                vec![ProjectEffect::RestoreHistory {
                    checkpoint_id,
                    scope,
                }]
            }
            ProjectMessage::RequestHistoryReinitialize => {
                if matches!(
                    self.history.maintenance,
                    HistoryMaintenanceStatus::Reinitializable { .. }
                ) {
                    self.modal = Some(ProjectModal::ReinitializeHistory);
                }
                Vec::new()
            }
            ProjectMessage::ConfirmHistoryReinitialize => {
                if self.modal.take() == Some(ProjectModal::ReinitializeHistory) {
                    vec![ProjectEffect::ReinitializeHistory]
                } else {
                    Vec::new()
                }
            }
            ProjectMessage::HistoryMaintenanceLoaded(status) => {
                self.history.maintenance = status;
                Vec::new()
            }
            ProjectMessage::HistoryReinitialized(message) => {
                self.history.maintenance = HistoryMaintenanceStatus::Available;
                self.history.maintenance_message = Some(message);
                self.history.error = None;
                Vec::new()
            }
            ProjectMessage::DismissModal => {
                if matches!(self.modal, Some(ProjectModal::HistoryRestoring { .. })) {
                    return Vec::new();
                }
                if matches!(self.modal, Some(ProjectModal::CommentThread { .. })) {
                    self.editor
                        .update(crate::EditorMessage::CancelDeleteCommentThread);
                }
                if self.settings_manager.is_some() && self.modal.is_none() {
                    if self.settings_cancel_pending {
                        self.settings_cancel_pending = false;
                    } else if self.settings_has_pending_changes() {
                        self.settings_cancel_pending = true;
                    } else {
                        self.update(ProjectMessage::ConfirmDiscardSettings);
                    }
                    return Vec::new();
                }
                let effects = Vec::new();
                self.close_after_filing = None;
                if self.modal.take().is_none() {
                    self.settings_manager = None;
                }
                effects
            }
            ProjectMessage::SaveSettingsManager => {
                let drafts = self.settings.style_property_drafts.clone();
                for ((style_id, property), value) in drafts {
                    self.update(ProjectMessage::SetStyleProperty {
                        style_id,
                        property,
                        value,
                    });
                }
                if self.modal.is_some() {
                    return Vec::new();
                }
                self.settings_baseline = None;
                self.settings_manager = None;
                self.settings_cancel_pending = false;
                std::mem::take(&mut self.settings_effects)
            }
            ProjectMessage::ConfirmDiscardSettings => {
                if let Some(baseline) = self.settings_baseline.take() {
                    self.settings = baseline;
                }
                self.settings_effects.clear();
                self.settings_manager = None;
                self.settings_cancel_pending = false;
                self.modal = None;
                self.sync_metadata_editors();
                Vec::new()
            }
            ProjectMessage::KeepEditingSettings => {
                self.settings_cancel_pending = false;
                Vec::new()
            }
            ProjectMessage::SelectRecentlyDeleted(node_id) => {
                self.recently_deleted.select(node_id);
                self.selected_deleted_preview_effect().into_iter().collect()
            }
            ProjectMessage::RestoreDeleted(node_id) => {
                if !self.recently_deleted.items.contains_key(&node_id) {
                    return Vec::new();
                }
                let location = self.recently_deleted.restore_location(&node_id);
                vec![ProjectEffect::RestoreDeletedSubtree { node_id, location }]
            }
            ProjectMessage::SetReducedMotion(_) | ProjectMessage::SetUiZoom(_) => Vec::new(),
            ProjectMessage::SetAppearance(appearance) => {
                self.settings.appearance = appearance;
                vec![ProjectEffect::ApplyAppearanceToAllWindows(appearance)]
            }
            ProjectMessage::ManageSettings(category) => {
                if matches!(
                    category,
                    SettingsCategory::Styles | SettingsCategory::Metadata
                ) {
                    if self.settings_baseline.is_none() {
                        self.settings_baseline = Some(self.settings.clone());
                        self.settings_effects.clear();
                    }
                    self.settings_cancel_pending = false;
                    self.settings_manager = Some(category);
                    if category == SettingsCategory::Styles
                        && let Some((id, _)) =
                            self.settings
                                .style_definitions
                                .iter()
                                .find(|(_, definition)| {
                                    definition.display_name == self.editor.active_style()
                                })
                    {
                        self.settings.selected_detail = Some(SettingsDetail::Style(id.clone()));
                    }
                }
                Vec::new()
            }
            ProjectMessage::RecordShortcut(id) => {
                self.settings.shortcut_recording = Some(id);
                self.settings.shortcut_error = None;
                Vec::new()
            }
            ProjectMessage::CancelShortcutRecording => {
                self.settings.shortcut_recording = None;
                self.settings.shortcut_error = None;
                Vec::new()
            }
            ProjectMessage::SetShortcutQuery(query) => {
                self.settings.shortcut_query = query;
                Vec::new()
            }
            ProjectMessage::ClearShortcut(_)
            | ProjectMessage::ResetShortcut(_)
            | ProjectMessage::ResetAllShortcuts => Vec::new(),
            ProjectMessage::SelectSettingsCategory(category) => {
                self.settings.shortcut_recording = None;
                if matches!(
                    category,
                    SettingsCategory::Styles | SettingsCategory::Metadata
                ) {
                    return self.update(ProjectMessage::ManageSettings(category));
                }
                self.settings.selected_category = category;
                if category == SettingsCategory::Dictionaries {
                    vec![ProjectEffect::LoadGlobalDictionary]
                } else {
                    Vec::new()
                }
            }
            ProjectMessage::EditDictionaryWord(value) => {
                self.settings.dictionaries.word_draft = value;
                // A delayed confirmation must never consume a newer edit.
                self.settings.dictionaries.submitted_word = None;
                Vec::new()
            }
            ProjectMessage::SetDictionaryQuery(value) => {
                self.settings.dictionaries.query = value;
                Vec::new()
            }
            ProjectMessage::AddDictionaryWord => {
                if self.settings.dictionaries.words().is_none() {
                    return Vec::new();
                }
                let word = self.settings.dictionaries.word_draft.trim().to_owned();
                if word.is_empty() {
                    return Vec::new();
                }
                if word.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    self.modal = Some(ProjectModal::Error {
                        title: "Enter one word".into(),
                        detail: "Dictionary entries cannot contain spaces or line breaks.".into(),
                    });
                    return Vec::new();
                }
                if self
                    .settings
                    .dictionaries
                    .words()
                    .is_some_and(|words| words.contains(&word))
                {
                    self.settings.dictionaries.word_draft.clear();
                    self.settings.dictionaries.submitted_word = None;
                    Vec::new()
                } else {
                    self.settings.dictionaries.submitted_word =
                        Some((self.settings.dictionaries.selected_scope, word.clone()));
                    if self.settings.dictionaries.selected_scope == DictionaryScope::Global {
                        vec![ProjectEffect::UpdateGlobalDictionaryWord { word, add: true }]
                    } else {
                        vec![ProjectEffect::UpdateDictionaryWord { word, add: true }]
                    }
                }
            }
            ProjectMessage::RemoveDictionaryWord(word) => {
                if self
                    .settings
                    .dictionaries
                    .words()
                    .is_some_and(|words| words.contains(&word))
                {
                    if self.settings.dictionaries.selected_scope == DictionaryScope::Global {
                        vec![ProjectEffect::UpdateGlobalDictionaryWord { word, add: false }]
                    } else {
                        vec![ProjectEffect::UpdateDictionaryWord { word, add: false }]
                    }
                } else {
                    Vec::new()
                }
            }
            ProjectMessage::SelectDictionaryScope(scope) => {
                self.settings.dictionaries.select_scope(scope);
                if scope == DictionaryScope::Global {
                    vec![ProjectEffect::LoadGlobalDictionary]
                } else {
                    Vec::new()
                }
            }
            ProjectMessage::BrowseExportDestination => {
                if !self.export.can_configure() {
                    return Vec::new();
                }
                self.export.state_before_destination_choice = Some(self.export.state.clone());
                self.export.state = ExportState::ChoosingDestination;
                vec![ProjectEffect::ChooseExportDestination]
            }
            ProjectMessage::SetExportDestination(destination) => {
                if !self.export.can_configure()
                    && !matches!(self.export.state, ExportState::ChoosingDestination)
                {
                    return Vec::new();
                }
                if let Some(destination) = destination {
                    self.export.destination = Some(destination);
                    self.export.state_before_destination_choice = None;
                    self.export.state = ExportState::Ready;
                } else if let Some(previous) = self.export.state_before_destination_choice.take() {
                    self.export.state = previous;
                }
                Vec::new()
            }
            ProjectMessage::SetExportNumbering(number_documents) => {
                if !self.export.can_configure() {
                    return Vec::new();
                }
                self.export.numbering_documents = number_documents;
                Vec::new()
            }
            ProjectMessage::SetExportTitleSetting(setting) => {
                if !self.export.can_configure() {
                    return Vec::new();
                }
                self.export.project_settings.emit_titles = setting;
                vec![ProjectEffect::SetProjectExportSettings(
                    self.export.project_settings,
                )]
            }
            ProjectMessage::SetExportPageBreak(starts_new_page) => {
                if !self.export.can_configure() {
                    return Vec::new();
                }
                self.export.project_settings.starts_new_page = starts_new_page;
                vec![ProjectEffect::SetProjectExportSettings(
                    self.export.project_settings,
                )]
            }
            ProjectMessage::StartExport => {
                if !self.export.can_start() {
                    return Vec::new();
                }
                self.export.state = ExportState::Planning;
                vec![ProjectEffect::ExportEntireManuscript {
                    number_documents: self.export.numbering_documents,
                    source_revision: self.project_revision,
                }]
            }
            ProjectMessage::CancelExport => {
                if self.export.can_cancel() {
                    self.export.state = ExportState::Cancelling;
                    vec![ProjectEffect::CancelExport]
                } else {
                    Vec::new()
                }
            }
            ProjectMessage::OpenExportResult => match &self.export.state {
                ExportState::Succeeded { artifact } => {
                    vec![ProjectEffect::OpenExportResult(artifact.token)]
                }
                _ => Vec::new(),
            },
            ProjectMessage::RevealExportResult => match &self.export.state {
                ExportState::Succeeded { artifact } => {
                    vec![ProjectEffect::RevealExportResult(artifact.token)]
                }
                _ => Vec::new(),
            },
            ProjectMessage::ExportPlanning => {
                if !matches!(self.export.state, ExportState::Cancelling) {
                    self.export.state = ExportState::Planning;
                }
                Vec::new()
            }
            ProjectMessage::ExportProgress { completed, total } => {
                if !matches!(self.export.state, ExportState::Cancelling) {
                    self.export.state = ExportState::Exporting {
                        completed: completed.min(total),
                        total,
                    };
                }
                Vec::new()
            }
            ProjectMessage::ExportCommitting => {
                if !matches!(self.export.state, ExportState::Cancelling) {
                    self.export.state = ExportState::Committing;
                }
                Vec::new()
            }
            ProjectMessage::ExportSucceeded(artifact) => {
                self.export.state = ExportState::Succeeded { artifact };
                Vec::new()
            }
            ProjectMessage::ExportCancelled => {
                self.export.state = ExportState::Cancelled;
                Vec::new()
            }
            ProjectMessage::ExportFailed(error) => {
                self.export.state = ExportState::Failed(error.clone());
                self.report_error("export", error);
                Vec::new()
            }
            ProjectMessage::MarkEditorDirty => {
                self.save.state = SaveState::Dirty {
                    current_revision: self.project_revision,
                };
                Vec::new()
            }
            ProjectMessage::MarkDirty(revision) => {
                self.project_revision = self.project_revision.max(revision);
                self.save.state = SaveState::Dirty {
                    current_revision: self.project_revision,
                };
                Vec::new()
            }
            ProjectMessage::StartSave(through_revision) => {
                self.save.state = SaveState::Saving { through_revision };
                vec![ProjectEffect::SaveThroughRevision(through_revision)]
            }
            ProjectMessage::SaveCompleted(revision) => {
                self.finish_save(revision);
                Vec::new()
            }
            ProjectMessage::SaveFailed(error) => {
                self.save.state = SaveState::Error(error.clone());
                self.save.recovery_intact = true;
                self.report_error("save", error);
                Vec::new()
            }
            ProjectMessage::RequestClose => {
                self.save.close_waiting = !self.save.claims_saved();
                Vec::new()
            }
            ProjectMessage::RetryCloseSave => {
                self.save.close_waiting = true;
                vec![ProjectEffect::SaveThroughRevision(self.project_revision)]
            }
            ProjectMessage::CancelClose => {
                self.save.close_waiting = false;
                Vec::new()
            }
            ProjectMessage::SetContentState(state) => {
                if let ContentState::Error(error) = &state {
                    self.report_error("project", error.clone());
                }
                self.content_state = state;
                Vec::new()
            }
            ProjectMessage::ToggleRecoveryDetails => {
                self.recovery.details_expanded = !self.recovery.details_expanded;
                Vec::new()
            }
            ProjectMessage::AcceptRecovery => {
                if self.content_state != ContentState::Recovery || self.recovery.resolving {
                    return Vec::new();
                }
                self.recovery.resolving = true;
                self.recovery.error = None;
                vec![ProjectEffect::FocusRecoveredEditor]
            }
            ProjectMessage::DiscardRecovery => {
                if self.content_state != ContentState::Recovery || self.recovery.resolving {
                    return Vec::new();
                }
                self.recovery.resolving = true;
                self.recovery.error = None;
                vec![ProjectEffect::DiscardRecovery]
            }
            ProjectMessage::RetryRecovery => {
                if self.content_state != ContentState::Recovery || self.recovery.resolving {
                    return Vec::new();
                }
                self.recovery.resolving = true;
                self.recovery.error = None;
                vec![ProjectEffect::ReconcileRecovery]
            }
            ProjectMessage::RecoveryDurablySaved => {
                self.recovery.durable_save_completed = true;
                self.save.recovery_intact = false;
                Vec::new()
            }
        }
    }

    fn metadata_effect(&self, field_id: &str) -> Option<ProjectEffect> {
        let definition = self.settings.metadata_definitions.get(field_id)?;
        let id = metadata_id_from_stable(field_id)?;
        Some(ProjectEffect::UpsertMetadataField(
            MetadataFieldDefinition {
                id,
                label: definition.label.clone(),
                description: definition.description.clone(),
                applicability: match definition.applicability {
                    MetadataFieldApplicability::Groups => DomainMetadataApplicability::Groups,
                    MetadataFieldApplicability::Documents => DomainMetadataApplicability::Documents,
                    MetadataFieldApplicability::GroupsAndDocuments => {
                        DomainMetadataApplicability::GroupsAndDocuments
                    }
                },
                text_kind: match definition.text_kind {
                    MetadataFieldTextKind::SingleLine => DomainMetadataTextKind::SingleLine,
                    MetadataFieldTextKind::Multiline => DomainMetadataTextKind::Multiline,
                },
                default_value: definition.default_value.clone(),
                visible_on_cards: definition.visible_on_cards,
            },
        ))
    }

    fn new_metadata_field_id(&self) -> String {
        for candidate in 1_u64.. {
            let mut bytes = *b"PMMETAFIELD00000";
            bytes[8..].copy_from_slice(&candidate.to_be_bytes());
            let id = stable_id_string(&bytes);
            if !self.settings.metadata_definitions.contains_key(&id) {
                return id;
            }
        }
        unreachable!("u64 ID space is not exhausted")
    }

    fn new_style_id(&self) -> (String, StyleId) {
        for candidate in 1_u64.. {
            let mut bytes = *b"PMCUSTSTYLE00000";
            bytes[8..].copy_from_slice(&candidate.to_be_bytes());
            let domain_id = StyleId::from_bytes(bytes);
            let id = stable_id_string(domain_id.as_bytes());
            if !self.settings.style_definitions.contains_key(&id) {
                return (id, domain_id);
            }
        }
        unreachable!("u64 ID space is not exhausted")
    }

    fn style_would_cycle(&self, style_id: &str, proposed_parent: Option<&str>) -> bool {
        let mut cursor = proposed_parent;
        while let Some(id) = cursor {
            if id == style_id {
                return true;
            }
            cursor = self.settings.style_definitions.get(id).and_then(|style| {
                style.inherits.as_ref().and_then(|parent| {
                    self.settings
                        .style_definitions
                        .iter()
                        .find_map(|(id, candidate)| {
                            (candidate.id == *parent).then_some(id.as_str())
                        })
                })
            });
        }
        false
    }

    fn activate_card(&mut self, node_id: String) -> Vec<ProjectEffect> {
        let Some((_section_id, document_id, title)) =
            self.explorer.nodes.get(&node_id).and_then(|node| {
                (node.kind == HierarchyNodeKind::Document).then(|| {
                    (
                        node.section_id.clone(),
                        node.document_id
                            .clone()
                            .expect("a document hierarchy node has a document ID"),
                        node.title.clone(),
                    )
                })
            })
        else {
            return Vec::new();
        };
        let pane = EditorPane::Primary;
        self.explorer.select(&node_id, SelectionGesture::Replace);
        self.sync_selection_context();
        self.last_activated_document = Some(document_id.clone());
        let _ = self.editor.update(EditorMessage::OpenTab {
            pane,
            tab: TabSpec::new(document_id.clone(), title),
        });
        match pane {
            EditorPane::Primary => vec![ProjectEffect::OpenDocumentInPrimary(document_id)],
            EditorPane::Companion => vec![ProjectEffect::OpenDocumentInCompanion(document_id)],
        }
    }

    fn open_hierarchy_node(
        &mut self,
        node_id: String,
        _requested_pane: Option<EditorPane>,
        preview: bool,
    ) -> Vec<ProjectEffect> {
        let Some((_section_id, document_id, title)) =
            self.explorer.nodes.get(&node_id).and_then(|node| {
                (node.kind == HierarchyNodeKind::Document).then(|| {
                    (
                        node.section_id.clone(),
                        node.document_id
                            .clone()
                            .expect("a document hierarchy node has a document ID"),
                        node.title.clone(),
                    )
                })
            })
        else {
            return Vec::new();
        };
        self.explorer.select(&node_id, SelectionGesture::Replace);
        self.sync_selection_context();
        let pane = EditorPane::Primary;
        let tab = TabSpec::new(document_id.clone(), title);
        if self
            .editor
            .update(if preview {
                EditorMessage::OpenPreviewTab { pane, tab }
            } else {
                EditorMessage::OpenTab { pane, tab }
            })
            .is_empty()
        {
            return Vec::new();
        }
        match pane {
            EditorPane::Primary => vec![ProjectEffect::OpenDocumentInPrimary(document_id)],
            EditorPane::Companion => vec![ProjectEffect::OpenDocumentInCompanion(document_id)],
        }
    }

    fn begin_rename_for_created_hierarchy(&mut self, prior_node_ids: &BTreeSet<String>) {
        let Some(pending) = self.pending_hierarchy_creation.take() else {
            return;
        };
        if pending.title.is_none() {
            self.pending_hierarchy_creation = Some(pending);
            return;
        }
        let expected_kind = match pending.kind {
            HierarchyItemKind::Group => HierarchyNodeKind::Group,
            HierarchyItemKind::Document => HierarchyNodeKind::Document,
        };
        let mut created = self.explorer.nodes.values().filter(|node| {
            !prior_node_ids.contains(&node.id)
                && node.parent.as_deref() == Some(pending.parent_id.as_str())
                && node.kind == expected_kind
        });
        let Some(node) = created.next() else {
            // A different asynchronous refresh can arrive before this create
            // workflow completes. Keep waiting for the authoritative node.
            self.pending_hierarchy_creation = Some(pending);
            return;
        };
        if created.next().is_some() {
            // More than one matching node means this completion cannot be
            // identified safely. Do not start editing an unrelated item.
            return;
        }
        let node_id = node.id.clone();
        self.explorer.select(&node_id, SelectionGesture::Replace);
        self.explorer.expanded.insert(pending.parent_id.clone());
        self.cards_expanded.insert(pending.parent_id);
        self.sync_selection_context();
        self.completed_hierarchy_creation = Some((node_id, pending.open_document));
    }

    pub(crate) fn take_completed_hierarchy_creation(&mut self) -> Option<(String, bool)> {
        self.completed_hierarchy_creation.take()
    }

    fn mount_creation_draft(&mut self) {
        let Some(pending) = self
            .pending_hierarchy_creation
            .as_ref()
            .filter(|p| p.title.is_none())
        else {
            return;
        };
        let Some(parent) = self.explorer.nodes.get_mut(&pending.parent_id) else {
            return;
        };
        let section = parent.section_id.clone();
        if !parent.children.iter().any(|id| id == CREATION_DRAFT_ID) {
            parent.children.push(CREATION_DRAFT_ID.into());
        }
        let title = self
            .hierarchy_rename
            .as_ref()
            .map(|r| r.title.as_str())
            .unwrap_or(if pending.kind == HierarchyItemKind::Group {
                "New Group"
            } else {
                "Untitled"
            });
        let mut node = HierarchyNode::new(
            CREATION_DRAFT_ID,
            title,
            &section,
            Some(&pending.parent_id),
            if pending.kind == HierarchyItemKind::Group {
                HierarchyNodeKind::Group
            } else {
                HierarchyNodeKind::Document
            },
        );
        node.document_id = None;
        self.explorer.nodes.insert(CREATION_DRAFT_ID.into(), node);
        self.explorer.expanded.insert(pending.parent_id.clone());
        self.cards_expanded.insert(pending.parent_id.clone());
        self.explorer
            .select(CREATION_DRAFT_ID, SelectionGesture::Replace);
        self.reconcile_synopsis_editors();
        self.sync_metadata_editors();
    }

    fn remove_creation_draft(&mut self) {
        if let Some(node) = self.explorer.nodes.remove(CREATION_DRAFT_ID)
            && let Some(parent) = node.parent.and_then(|id| self.explorer.nodes.get_mut(&id))
        {
            parent.children.retain(|id| id != CREATION_DRAFT_ID);
        }
        self.explorer.selected.remove(CREATION_DRAFT_ID);
        self.cards_expanded.remove(CREATION_DRAFT_ID);
        self.synopsis_editors.remove(CREATION_DRAFT_ID);
        self.synopsis_drafts.remove(CREATION_DRAFT_ID);
        self.metadata_editors
            .retain(|(node, _), _| node != CREATION_DRAFT_ID);
        self.metadata_values
            .retain(|(node, _), _| node != CREATION_DRAFT_ID);
        self.metadata_drafts
            .retain(|(node, _), _| node != CREATION_DRAFT_ID);
    }

    fn drop_hierarchy(
        &mut self,
        source_id: String,
        destination: DragDestination,
    ) -> Vec<ProjectEffect> {
        if destination == DragDestination::BeforeSibling(source_id.clone()) {
            return Vec::new();
        }
        if self.explorer.drag_validity(&source_id, destination.clone()) != DragValidity::Allowed {
            return Vec::new();
        }
        if let DragDestination::EditorPane(pane) = destination {
            let Some(node) = self.explorer.nodes.get(&source_id) else {
                return Vec::new();
            };
            let Some(document_id) = node.document_id.clone() else {
                return Vec::new();
            };
            let title = node.title.clone();
            let _ = self.editor.update(EditorMessage::OpenTab {
                pane,
                tab: TabSpec::new(document_id.clone(), title),
            });
            return match pane {
                EditorPane::Primary => vec![ProjectEffect::OpenDocumentInPrimary(document_id)],
                EditorPane::Companion => vec![ProjectEffect::OpenDocumentInCompanion(document_id)],
            };
        }
        let node_ids = if self.explorer.selected.contains(&source_id) {
            self.explorer
                .normalized_selected_ids()
                .into_iter()
                .map(str::to_owned)
                .collect()
        } else {
            vec![source_id]
        };
        if let DragDestination::IntoGroup(group) = &destination {
            self.explorer.expanded.insert(group.clone());
        }
        vec![ProjectEffect::MoveHierarchy {
            node_ids,
            destination,
        }]
    }

    fn search_effect(&self) -> ProjectEffect {
        ProjectEffect::SearchProject {
            query: self.global_search.query.clone(),
            case_sensitive: self.global_search.case_sensitive,
            whole_word: self.global_search.whole_word,
            generation: self.global_search.query_generation,
        }
    }

    fn ticket_revision_is_live(&self, ticket: &ProjectTaskTicket) -> bool {
        match ticket.task {
            ProjectTask::ReplacementPreview
            | ProjectTask::ApplyReplacement
            | ProjectTask::RestoreHistory { .. }
            | ProjectTask::RestoreDeleted { .. }
            | ProjectTask::PreviewDeleted { .. }
            | ProjectTask::ReconcileRecovery
            | ProjectTask::AcceptRecovery
            | ProjectTask::DiscardRecovery => {
                ticket.captured_project_revision == self.project_revision
            }
            ProjectTask::GlobalSearch { generation } => {
                generation == self.global_search.query_generation
            }
            ProjectTask::LoadHistory
            | ProjectTask::PreviewHistory { .. }
            | ProjectTask::Save { .. }
            | ProjectTask::Export { .. }
            | ProjectTask::PersistWorkspace => true,
        }
    }

    fn apply_completion(&mut self, completion: ProjectTaskCompletion) -> bool {
        match completion.payload {
            ProjectTaskPayload::SearchBatch { results, finished } => {
                self.global_search.append_results(results);
                self.global_search.complete = finished;
                self.global_search.error = None;
                true
            }
            ProjectTaskPayload::ReplacementPreviewReady => {
                self.replacement_preview.open = true;
                self.replacement_preview
                    .mark_ready(completion.ticket.captured_project_revision);
                true
            }
            ProjectTaskPayload::ReplacementApplied { revision }
            | ProjectTaskPayload::HistoryRestored { revision }
            | ProjectTaskPayload::DeletedRestored { revision } => {
                self.project_revision = revision;
                self.save.state = SaveState::Dirty {
                    current_revision: revision,
                };
                if matches!(completion.ticket.task, ProjectTask::ApplyReplacement) {
                    self.replacement_preview.close();
                }
                true
            }
            ProjectTaskPayload::RecoveryAccepted { revision } => {
                self.project_revision = revision;
                self.save.state = SaveState::SavedThrough(revision);
                self.recovery.accepted = true;
                self.recovery.durable_save_completed = true;
                self.recovery.resolving = false;
                self.recovery.error = None;
                self.content_state = self.ready_content_state();
                true
            }
            ProjectTaskPayload::RecoveryCanceled => {
                self.recovery.resolving = false;
                self.recovery.error = None;
                self.content_state = ContentState::Recovery;
                true
            }
            ProjectTaskPayload::RecoveryDiscarded { revision } => {
                self.project_revision = revision;
                self.save.state = SaveState::SavedThrough(revision);
                self.recovery.accepted = false;
                self.recovery.durable_save_completed = false;
                self.recovery.resolving = false;
                self.recovery.error = None;
                self.content_state = self.ready_content_state();
                true
            }
            ProjectTaskPayload::RecoveryUnavailable => {
                self.recovery = RecoveryState {
                    accepted: false,
                    durable_save_completed: false,
                    accepted_records: 0,
                    affected_documents: Vec::new(),
                    isolation: None,
                    error: None,
                    resolving: false,
                    details_expanded: false,
                };
                self.content_state = self.ready_content_state();
                true
            }
            ProjectTaskPayload::RecoveryAvailable {
                accepted_records,
                affected_documents,
                isolation,
            } => {
                self.recovery.accepted_records = accepted_records;
                self.recovery.affected_documents = affected_documents;
                self.recovery.isolation = isolation;
                self.recovery.error = None;
                self.recovery.resolving = false;
                self.content_state = ContentState::Recovery;
                true
            }
            ProjectTaskPayload::HistoryLoaded { checkpoints } => {
                self.history.checkpoints = checkpoints;
                self.history.invalidate_timeline_layout();
                self.history.loading_more = false;
                if !self.history.selected_original
                    && self
                        .history
                        .selected_checkpoint_id
                        .as_ref()
                        .is_some_and(|selected| {
                            !self
                                .history
                                .checkpoints
                                .iter()
                                .any(|checkpoint| &checkpoint.checkpoint_id == selected)
                        })
                {
                    self.history.selected_checkpoint_id = None;
                    self.history.preview = None;
                    self.history.comparison = None;
                }
                self.history.error = None;
                true
            }
            ProjectTaskPayload::HistoryPreviewReady {
                preview,
                current_document,
                comparison,
            } => {
                self.history.preview = Some(*preview);
                self.history.current_document = current_document;
                self.history.comparison = comparison;
                self.history.error = None;
                true
            }
            ProjectTaskPayload::DeletedPreviewReady {
                node_id,
                checkpoint_id: _,
                document_id,
                semantic,
            } => self
                .recently_deleted
                .set_preview(&node_id, &document_id, semantic),
            ProjectTaskPayload::SavedThrough(revision) => {
                self.finish_save(revision);
                true
            }
            ProjectTaskPayload::ExportPlanning => {
                if !matches!(self.export.state, ExportState::Cancelling) {
                    self.export.state = ExportState::Planning;
                }
                true
            }
            ProjectTaskPayload::ExportProgress { completed, total } => {
                if !matches!(self.export.state, ExportState::Cancelling) {
                    self.export.state = ExportState::Exporting {
                        completed: completed.min(total),
                        total,
                    };
                }
                true
            }
            ProjectTaskPayload::ExportCommitting => {
                if !matches!(self.export.state, ExportState::Cancelling) {
                    self.export.state = ExportState::Committing;
                }
                true
            }
            ProjectTaskPayload::ExportSucceeded { artifact } => {
                self.export.state = ExportState::Succeeded { artifact };
                true
            }
            ProjectTaskPayload::ExportCancelled => {
                self.export.state = ExportState::Cancelled;
                true
            }
            ProjectTaskPayload::WorkspacePersisted => true,
            ProjectTaskPayload::Failed(error) => {
                match completion.ticket.task {
                    ProjectTask::GlobalSearch { .. } => self.global_search.error = Some(error),
                    ProjectTask::LoadHistory
                    | ProjectTask::PreviewHistory { .. }
                    | ProjectTask::RestoreHistory { .. } => {
                        self.history.loading_more = false;
                        self.history.error = Some(error);
                    }
                    ProjectTask::PreviewDeleted { .. } => {}
                    ProjectTask::Export { .. } => self.export.state = ExportState::Failed(error),
                    ProjectTask::Save { .. } => {
                        self.save.state = SaveState::Error(error);
                        self.save.recovery_intact = true;
                    }
                    ProjectTask::ReconcileRecovery
                    | ProjectTask::AcceptRecovery
                    | ProjectTask::DiscardRecovery => {
                        self.recovery.error = Some(error);
                        self.recovery.resolving = false;
                        self.content_state = ContentState::Recovery;
                        self.save.recovery_intact = true;
                    }
                    ProjectTask::ReplacementPreview | ProjectTask::ApplyReplacement => {
                        self.replacement_preview.mark_failed(error);
                    }
                    ProjectTask::RestoreDeleted { .. } | ProjectTask::PersistWorkspace => {
                        self.content_state = ContentState::Error(error)
                    }
                }
                true
            }
        }
    }

    fn ready_content_state(&self) -> ContentState {
        if self
            .explorer
            .nodes
            .values()
            .any(|node| node.kind == HierarchyNodeKind::Document)
        {
            ContentState::Ready
        } else {
            ContentState::Empty
        }
    }

    fn finish_save(&mut self, revision: u64) {
        if revision < self.project_revision {
            self.save.state = SaveState::Dirty {
                current_revision: self.project_revision,
            };
        } else {
            self.save.state = SaveState::SavedThrough(revision);
            self.save.close_waiting = false;
        }
    }
}

fn project_payload_matches(task: &ProjectTask, payload: &ProjectTaskPayload) -> bool {
    matches!(
        (task, payload),
        (
            ProjectTask::GlobalSearch { .. },
            ProjectTaskPayload::SearchBatch { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::ReplacementPreview,
            ProjectTaskPayload::ReplacementPreviewReady | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::ApplyReplacement,
            ProjectTaskPayload::ReplacementApplied { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::LoadHistory,
            ProjectTaskPayload::HistoryLoaded { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::PreviewHistory { .. },
            ProjectTaskPayload::HistoryPreviewReady { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::PreviewDeleted { .. },
            ProjectTaskPayload::DeletedPreviewReady { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::RestoreHistory { .. },
            ProjectTaskPayload::HistoryRestored { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::RestoreDeleted { .. },
            ProjectTaskPayload::DeletedRestored { .. } | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::Save { .. },
            ProjectTaskPayload::SavedThrough(_) | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::Export { .. },
            ProjectTaskPayload::ExportPlanning
                | ProjectTaskPayload::ExportProgress { .. }
                | ProjectTaskPayload::ExportCommitting
                | ProjectTaskPayload::ExportSucceeded { .. }
                | ProjectTaskPayload::ExportCancelled
                | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::ReconcileRecovery,
            ProjectTaskPayload::RecoveryUnavailable
                | ProjectTaskPayload::RecoveryAvailable { .. }
                | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::AcceptRecovery,
            ProjectTaskPayload::RecoveryAccepted { .. }
                | ProjectTaskPayload::RecoveryCanceled
                | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::DiscardRecovery,
            ProjectTaskPayload::RecoveryDiscarded { .. }
                | ProjectTaskPayload::RecoveryCanceled
                | ProjectTaskPayload::Failed(_)
        ) | (
            ProjectTask::PersistWorkspace,
            ProjectTaskPayload::WorkspacePersisted | ProjectTaskPayload::Failed(_)
        )
    )
}

fn project_payload_claim_is_exact(task: &ProjectTask, payload: &ProjectTaskPayload) -> bool {
    match (task, payload) {
        (
            ProjectTask::Save { through_revision },
            ProjectTaskPayload::SavedThrough(saved_revision),
        ) => through_revision == saved_revision,
        (
            ProjectTask::PreviewHistory { checkpoint_id },
            ProjectTaskPayload::HistoryPreviewReady {
                preview,
                current_document,
                comparison,
            },
        ) => {
            checkpoint_id == &preview.checkpoint.checkpoint_id
                && comparison.as_ref().is_none_or(|comparison| {
                    comparison.checkpoint_id == preview.checkpoint.checkpoint_id
                        && preview
                            .document
                            .as_ref()
                            .is_some_and(|document| document.document_id == comparison.document_id)
                        && current_document
                            .as_ref()
                            .is_some_and(|document| document.document_id == comparison.document_id)
                })
        }
        (
            ProjectTask::PreviewDeleted {
                node_id,
                checkpoint_id,
                document_id,
            },
            ProjectTaskPayload::DeletedPreviewReady {
                node_id: result_node,
                checkpoint_id: result_checkpoint,
                document_id: result_document,
                ..
            },
        ) => {
            node_id == result_node
                && checkpoint_id == result_checkpoint
                && document_id == result_document
        }
        _ => true,
    }
}

fn same_task_family(left: &ProjectTask, right: &ProjectTask) -> bool {
    matches!(
        (left, right),
        (
            ProjectTask::GlobalSearch { .. },
            ProjectTask::GlobalSearch { .. }
        ) | (
            ProjectTask::ReplacementPreview,
            ProjectTask::ReplacementPreview
        ) | (ProjectTask::ApplyReplacement, ProjectTask::ApplyReplacement)
            | (ProjectTask::LoadHistory, ProjectTask::LoadHistory)
            | (
                ProjectTask::PreviewHistory { .. },
                ProjectTask::PreviewHistory { .. }
            )
            | (
                ProjectTask::PreviewDeleted { .. },
                ProjectTask::PreviewDeleted { .. }
            )
            | (
                ProjectTask::RestoreHistory { .. },
                ProjectTask::RestoreHistory { .. }
            )
            | (
                ProjectTask::RestoreDeleted { .. },
                ProjectTask::RestoreDeleted { .. }
            )
            | (ProjectTask::Save { .. }, ProjectTask::Save { .. })
            | (ProjectTask::Export { .. }, ProjectTask::Export { .. })
            | (ProjectTask::AcceptRecovery, ProjectTask::AcceptRecovery)
            | (
                ProjectTask::ReconcileRecovery,
                ProjectTask::ReconcileRecovery
            )
            | (ProjectTask::DiscardRecovery, ProjectTask::DiscardRecovery)
            | (ProjectTask::PersistWorkspace, ProjectTask::PersistWorkspace)
    )
}

fn metadata_id_from_stable(value: &str) -> Option<MetadataFieldId> {
    stable_id_bytes(value).map(MetadataFieldId::from_bytes)
}

fn set_style_property(
    properties: &mut StyleProperties,
    property: StyleProperty,
    value: &str,
) -> bool {
    property.set(properties, value) && style_properties_are_finite(properties)
}

fn style_properties_are_finite(properties: &StyleProperties) -> bool {
    [
        properties.font_size_points,
        properties.first_line_indent_points,
        properties.left_indent_points,
        properties.right_indent_points,
        properties.line_spacing,
        properties.space_before_points,
        properties.space_after_points,
    ]
    .into_iter()
    .flatten()
    .all(f32::is_finite)
}

fn research_originals_from_project(
    project: &Project,
) -> BTreeMap<String, Vec<ResearchOriginalView>> {
    let mut result = BTreeMap::<String, Vec<ResearchOriginalView>>::new();
    for (source_id, original) in &project.research_originals {
        result
            .entry(stable_id_string(original.document.as_bytes()))
            .or_default()
            .push(ResearchOriginalView {
                source_id: *source_id,
                filename: original.filename.clone(),
                sha256: original.sha256,
            });
    }
    result
}

fn metadata_values_from_project(project: &Project) -> BTreeMap<(String, String), String> {
    project
        .nodes
        .iter()
        .flat_map(|(node_id, node)| {
            let node_id = stable_id_string(node_id.as_bytes());
            node.metadata.iter().map(move |(field_id, value)| {
                (
                    (node_id.clone(), stable_id_string(field_id.as_bytes())),
                    value.clone(),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn conversation_actions_have_one_rename_target() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let first = workspace.assistant_thread_mut(Tab::Ask);
        first.auto_title = false;
        first.title = "First".into();
        let first_id = first.id.clone();
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        let second_id = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace.update(Msg::BeginAssistantConversationRenameById(first_id.clone()));
        workspace.update(Msg::BeginAssistantConversationRenameById(second_id.clone()));
        assert!(
            !workspace
                .assistant_conversation(&first_id)
                .unwrap()
                .renaming
        );
        assert!(
            workspace
                .assistant_conversation(&second_id)
                .unwrap()
                .renaming
        );
        workspace.update(Msg::BeginAssistantConversationDeleteById(first_id.clone()));
        assert!(
            !workspace
                .assistant_conversation(&second_id)
                .unwrap()
                .renaming
        );
        assert!(
            workspace
                .assistant_conversation(&first_id)
                .unwrap()
                .confirming_delete
        );
    }
    #[test]
    fn new_chat_reuses_untitled_empty_conversation_but_keeps_work_and_manual_names() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let id = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace.assistant_thread_mut(Tab::Ask).draft = "   ".into();
        workspace.update(Msg::NewAssistantConversation(Tab::Research));
        assert_eq!(workspace.assistant_thread_mut(Tab::Ask).id, id);
        assert_eq!(workspace.assistant_conversation_choices(Tab::Ask).len(), 1);
        workspace.assistant_thread_mut(Tab::Ask).title = "My notes".into();
        workspace.assistant_thread_mut(Tab::Ask).auto_title = false;
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        assert_ne!(workspace.assistant_thread_mut(Tab::Ask).id, id);
        let second = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace.assistant_thread_mut(Tab::Ask).draft = "Unsent draft".into();
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        assert_ne!(workspace.assistant_thread_mut(Tab::Ask).id, second);
        assert_eq!(
            workspace.assistant_conversation(&second).unwrap().draft,
            "Unsent draft"
        );
        let third = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace
            .assistant_thread_mut(Tab::Ask)
            .remember_interrupted("Stopped request".into(), Tab::Ask);
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        assert_ne!(workspace.assistant_thread_mut(Tab::Ask).id, third);
    }

    #[test]
    fn restored_automatic_titles_use_first_reply_and_preserve_manual_names() {
        use super::{AssistantDockTab as Tab, AssistantTurn, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let manual = workspace.assistant_thread_mut(Tab::Ask);
        manual.title = "Harbor tides".into();
        manual.auto_title = false;
        let manual_id = manual.id.clone();
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        let automatic = workspace.assistant_thread_mut(Tab::Ask);
        automatic.title = "Please can you explain the tides and their impact on this harbor".into();
        automatic.auto_title = true;
        let automatic_id = automatic.id.clone();
        let result = parchmint_ui_api::AssistantWorkflowResult {
            response: parchmint_assistant_api::AssistantResponse {
                text: "# Harbor tides\nUseful details".into(),
                project_citations: Vec::new(),
                unverified_project_citations: Vec::new(),
                web_citations: Vec::new(),
                tool_calls: Vec::new(),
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
            history_document_ids: None,
            notes_derived: false,
            edit_proposal_target: None,
        };
        automatic.turns.push(AssistantTurn {
            mode: Tab::Ask,
            question: "Please can you explain the tides and their impact on this harbor".into(),
            result,
        });
        let saved = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        reopened.restore_assistant_conversations(saved).unwrap();
        assert_eq!(
            reopened.assistant_conversation(&manual_id).unwrap().title,
            "Harbor tides"
        );
        assert!(
            !reopened
                .assistant_conversation(&manual_id)
                .unwrap()
                .auto_title
        );
        assert_eq!(
            reopened
                .assistant_conversation(&automatic_id)
                .unwrap()
                .title,
            "Harbor tides (2)"
        );
        // Reopening the refined history is stable and does not add another suffix.
        let saved_again = reopened.assistant_conversation_snapshot();
        reopened
            .restore_assistant_conversations(saved_again)
            .unwrap();
        assert_eq!(
            reopened
                .assistant_conversation(&automatic_id)
                .unwrap()
                .title,
            "Harbor tides (2)"
        );
    }

    #[test]
    fn conversations_escape_cancels_row_actions_before_returning_to_the_chat() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let first = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        workspace.update(Msg::ToggleAssistantConversationList(Tab::Ask));
        workspace.update(Msg::SetAssistantConversationSearch("draft".into()));
        workspace.update(Msg::SetAssistantConversationRowMenu(Some(first.clone())));
        workspace.update(Msg::BeginAssistantConversationRenameById(first.clone()));
        assert_eq!(workspace.dismiss_assistant_conversations(), Some(true));
        assert!(!workspace.assistant_conversation(&first).unwrap().renaming);
        assert_eq!(
            workspace
                .assistant_thread(Tab::Ask)
                .unwrap()
                .conversation_search,
            "draft"
        );
        workspace.update(Msg::BeginAssistantConversationDeleteById(first.clone()));
        assert_eq!(workspace.dismiss_assistant_conversations(), Some(true));
        assert!(
            !workspace
                .assistant_conversation(&first)
                .unwrap()
                .confirming_delete
        );
        assert_eq!(workspace.dismiss_assistant_conversations(), Some(false));
        assert_eq!(workspace.dismiss_assistant_conversations(), None);
        assert!(workspace.assistant_conversation(&first).is_some());
    }

    #[test]
    fn conversation_search_and_row_actions_preserve_active_and_running_chats() {
        use super::{AssistantDockTab as Tab, AssistantPending, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let first = workspace.assistant_thread_mut(Tab::Ask);
        first.title = "Harbor notes".into();
        first.draft = "Tide records".into();
        let first_id = first.id.clone();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        first.pending = Some(AssistantPending {
            mode: Tab::Ask,
            id: 1,
            prompt: "Harbor question".into(),
            cancelled: cancelled.clone(),
            note_origin: None,
            edit_origin: None,
        });
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        let second = workspace.assistant_thread_mut(Tab::Ask);
        second.title = "Timeline".into();
        second.draft = "Keep my draft".into();
        let second_id = second.id.clone();
        workspace.update(Msg::ToggleAssistantConversationList(Tab::Ask));
        workspace.update(Msg::SetAssistantConversationSearch("TIDE".into()));
        assert_eq!(
            workspace.assistant_conversation_search_results()[0].id,
            first_id
        );
        workspace.update(Msg::BeginAssistantConversationRenameById(first_id.clone()));
        workspace.update(Msg::SetAssistantConversationName {
            tab: Tab::Ask,
            conversation_id: first_id.clone(),
            name: "Port research".into(),
        });
        workspace.update(Msg::CommitAssistantConversationRename {
            tab: Tab::Ask,
            conversation_id: first_id.clone(),
        });
        assert_eq!(workspace.assistant_thread(Tab::Ask).unwrap().id, second_id);
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().draft,
            "Keep my draft"
        );
        assert!(
            workspace
                .assistant_conversation(&first_id)
                .unwrap()
                .pending
                .is_some()
        );
        assert!(
            !workspace
                .assistant_conversation(&first_id)
                .unwrap()
                .auto_title
        );
        workspace.update(Msg::SetAssistantConversationSearch("port".into()));
        assert_eq!(
            workspace.assistant_conversation_search_results()[0].label,
            "Port research"
        );
        workspace.update(Msg::SetAssistantConversationSearch(String::new()));
        assert_eq!(
            workspace.assistant_conversation_search_results()[0].id,
            second_id
        );
        workspace.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: first_id.clone(),
        });
        assert!(!workspace.assistant_thread(Tab::Ask).unwrap().list_open);
        assert!(
            workspace
                .assistant_thread(Tab::Ask)
                .unwrap()
                .pending
                .is_some()
        );
        workspace.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: second_id.clone(),
        });
        workspace.update(Msg::BeginAssistantConversationDeleteById(first_id.clone()));
        workspace.update(Msg::ConfirmAssistantConversationDelete {
            tab: Tab::Ask,
            conversation_id: first_id.clone(),
        });
        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
        assert!(workspace.assistant_conversation(&first_id).is_none());
        assert_eq!(workspace.assistant_thread(Tab::Ask).unwrap().id, second_id);
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().draft,
            "Keep my draft"
        );
    }

    #[test]
    fn automatic_chat_titles_are_concise_contextual_and_respect_manual_names() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg, assistant_topic_title};
        assert_eq!(
            assistant_topic_title(
                "Please can you summarize tide patterns around the old harbor before the storm arrives",
                "",
                None
            ),
            "Tide patterns around the old harbor before"
        );
        assert_eq!(
            assistant_topic_title("Explain this document", "", Some("Keeper's journal")),
            "Keeper's journal"
        );
        assert_eq!(
            assistant_topic_title("Explain British dialects", "", Some("Journal")),
            "British dialects"
        );
        assert_eq!(
            assistant_topic_title("Writing style", "", Some("Journal")),
            "Writing style"
        );
        assert_eq!(
            assistant_topic_title("Help me with this", "# Harbor geography\nDetails", None),
            "Harbor geography"
        );
        let mut workspace = super::ProjectWorkspace::from_fixture(crate::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let id = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace.update_assistant_auto_title(&id, "Please explain tides", "", None);
        assert_eq!(
            workspace.assistant_conversation(&id).unwrap().title,
            "Tides"
        );
        workspace.update_assistant_auto_title(
            &id,
            "Please explain tides",
            "# Harbor tides\nAn answer",
            None,
        );
        assert_eq!(
            workspace.assistant_conversation(&id).unwrap().title,
            "Harbor tides"
        );
        workspace.update(Msg::BeginAssistantConversationRenameById(id.clone()));
        workspace.update(Msg::SetAssistantConversationName {
            tab: Tab::Ask,
            conversation_id: id.clone(),
            name: "My working title".into(),
        });
        workspace.update(Msg::CommitAssistantConversationRename {
            tab: Tab::Ask,
            conversation_id: id.clone(),
        });
        workspace.update_assistant_auto_title(
            &id,
            "Please explain tides",
            "# A later answer heading",
            None,
        );
        assert_eq!(
            workspace.assistant_conversation(&id).unwrap().title,
            "My working title"
        );
        let saved = workspace.assistant_conversation_snapshot();
        assert!(
            !saved
                .threads
                .iter()
                .find(|thread| thread.id == id)
                .unwrap()
                .auto_title
        );
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        let next = workspace.assistant_thread_mut(Tab::Ask).id.clone();
        workspace.update_assistant_auto_title(&next, "My working title", "", None);
        assert_eq!(
            workspace.assistant_conversation(&next).unwrap().title,
            "My working title (2)"
        );
    }

    #[test]
    fn prompt_recall_preserves_multiline_navigation_and_restores_scratch() {
        use iced::widget::text_editor::{Content, Cursor, Position};
        let mut thread = super::AssistantThread::new();
        thread.record_prompt("First prompt");
        thread.record_prompt("Second\nprompt é");
        thread.draft = "Unsent\ndraft".into();
        thread.draft_editor = Content::with_text(&thread.draft);
        thread.draft_editor.move_to(Cursor {
            position: Position { line: 1, column: 2 },
            selection: None,
        });
        assert!(!thread.can_browse_prompt(-1));
        assert!(!thread.can_browse_prompt(1));
        thread.draft_editor.move_to(Cursor {
            position: Position { line: 0, column: 0 },
            selection: None,
        });
        let scratch_cursor = thread.draft_editor.cursor();
        thread.browse_prompt(-1);
        assert_eq!(thread.draft, "Second\nprompt é");
        assert!(thread.can_browse_prompt(-1));
        assert!(
            !thread.can_browse_prompt(1),
            "Down at the start of a multiline prompt navigates text"
        );
        thread.browse_prompt(-1);
        assert_eq!(thread.draft, "First prompt");
        thread.browse_prompt(-1);
        assert_eq!(thread.draft, "First prompt");
        thread.draft_editor.move_to(Cursor {
            position: Position {
                line: 0,
                column: thread.draft.len(),
            },
            selection: None,
        });
        thread.browse_prompt(1);
        assert_eq!(thread.draft, "Second\nprompt é");
        thread.browse_prompt(1);
        assert_eq!(thread.draft, "Unsent\ndraft");
        assert_eq!(thread.draft_editor.cursor(), scratch_cursor);
        assert!(!thread.can_browse_prompt(1));
        thread.draft_editor.move_to(Cursor {
            position: Position { line: 0, column: 0 },
            selection: Some(Position { line: 0, column: 3 }),
        });
        assert!(
            !thread.can_browse_prompt(-1),
            "selection arrows never recall prompts"
        );
    }

    #[test]
    fn prompt_recall_is_bounded_durable_per_chat_and_edits_detach() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        use iced::widget::text_editor::{Action, Edit};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let thread = workspace.assistant_thread_mut(Tab::Ask);
        let first_id = thread.id.clone();
        thread.record_prompt("   ");
        for index in 0..70 {
            thread.record_prompt(&format!("Prompt {index}"));
        }
        thread.record_prompt("Prompt 69");
        assert_eq!(thread.prompt_history.len(), 64);
        assert_eq!(thread.prompt_history[0], "Prompt 6");
        thread.remember_interrupted("Prompt 69".into(), Tab::Ask);
        thread.browse_prompt(-1);
        workspace.update(Msg::EditAssistantDraft {
            tab: Tab::Ask,
            conversation_id: first_id.clone(),
            action: Action::Edit(Edit::Insert('!')),
        });
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().draft,
            "!Prompt 69"
        );
        assert!(
            workspace
                .assistant_thread(Tab::Ask)
                .unwrap()
                .prompt_browse
                .is_none()
        );
        workspace.update(Msg::NewAssistantConversation(Tab::Research));
        let second_id = workspace
            .assistant_thread(Tab::Research)
            .unwrap()
            .id
            .clone();
        assert_ne!(second_id, first_id);
        let second = workspace.assistant_thread_mut(Tab::Research);
        assert!(!second.can_browse_prompt(-1));
        second.record_prompt("Research this harbor");
        let saved = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        reopened.restore_assistant_conversations(saved).unwrap();
        let second = reopened.assistant_thread_mut(Tab::Research);
        second.browse_prompt(-1);
        assert_eq!(second.draft, "Research this harbor");
        reopened.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: first_id,
        });
        let first = reopened.assistant_thread_mut(Tab::Ask);
        assert_eq!(first.draft, "!Prompt 69");
        first.browse_prompt(-1);
        assert_eq!(
            first.draft, "Prompt 69",
            "cancelled accepted requests remain recallable after reopening"
        );
        assert!(
            !first
                .prompt_history
                .iter()
                .any(|prompt| prompt == "Research this harbor")
        );
    }

    #[test]
    fn assistant_draft_undo_history_is_bounded() {
        let mut history = Vec::new();
        let content: iced::widget::text_editor::Content = iced::widget::text_editor::Content::new();
        let cursor = content.cursor();
        for _ in 0..100 {
            super::remember_assistant_draft(&mut history, &"x".repeat(32 * 1024), cursor);
        }
        assert!(history.len() <= 64);
        assert!(history.iter().map(|entry| entry.text.len()).sum::<usize>() <= 1024 * 1024);
        super::remember_assistant_draft(&mut history, &"x".repeat(1024 * 1024 + 1), cursor);
        assert!(history.is_empty());
    }

    #[test]
    fn oversized_draft_is_preserved_when_it_cannot_be_redone_safely() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let tab = super::AssistantDockTab::Ask;
        workspace.update(super::ProjectMessage::SelectAssistantTab(tab));
        let thread = workspace.assistant_thread_mut(tab);
        thread.draft = "x".repeat(super::ASSISTANT_DRAFT_HISTORY_BYTES + 1);
        thread.draft_editor = iced::widget::text_editor::Content::with_text(&thread.draft);
        let cursor = thread.draft_editor.cursor();
        super::remember_assistant_draft(&mut thread.draft_undo, "small draft", cursor);
        let conversation_id = thread.id.clone();
        workspace.update(super::ProjectMessage::UndoAssistantDraft {
            tab,
            conversation_id,
            redo: false,
        });
        let thread = workspace.assistant_thread(tab).unwrap();
        assert_eq!(thread.draft.len(), super::ASSISTANT_DRAFT_HISTORY_BYTES + 1);
        assert_eq!(thread.draft_undo.len(), 1);
        assert_eq!(
            thread.error.as_deref(),
            Some(super::ASSISTANT_DRAFT_HISTORY_ERROR)
        );
    }

    #[test]
    fn compatible_streaming_requires_opt_in_again_for_a_changed_endpoint() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(super::ProjectMessage::SetAssistantEndpoint(
            "http://localhost:1/v1".into(),
        ));
        workspace.update(super::ProjectMessage::SetAssistantStreaming(true));
        workspace.update(super::ProjectMessage::SetAssistantEndpoint(
            "http://localhost:1/v1".into(),
        ));
        assert!(workspace.assistant_settings().profile.compatible_streaming);
        workspace.update(super::ProjectMessage::SetAssistantEndpoint(
            "http://localhost:2/v1".into(),
        ));
        assert!(!workspace.assistant_settings().profile.compatible_streaming);
    }

    #[test]
    fn legacy_thread_migrates_to_an_identified_active_conversation() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace
            .restore_assistant_conversations(parchmint_ui_api::AssistantConversationState {
                threads: vec![parchmint_ui_api::AssistantSavedThread {
                    mode: parchmint_assistant_api::AssistantMode::Ask,
                    id: String::new(),
                    title: String::new(),
                    auto_title: false,
                    active: false,
                    research_import: None,
                    draft: "legacy draft".into(),
                    prompt_history: Vec::new(),
                    turns: Vec::new(),
                    note_proposal: None,
                    interrupted_prompts: Vec::new(),
                    interrupted_modes: Vec::new(),
                    pinned_context: Vec::new(),
                    excluded_context: Vec::new(),
                    context_scope: None,
                    selection_only: false,
                }],
                research_import: None,
            })
            .unwrap();
        let saved = workspace.assistant_conversation_snapshot();
        assert!(!saved.threads[0].id.is_empty());
        assert!(saved.threads[0].active && saved.threads[0].auto_title);
        assert_eq!(saved.threads[0].draft, "legacy draft");
    }

    #[test]
    fn conversations_keep_independent_drafts_and_inherit_restrictions() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let first = workspace.assistant_thread(Tab::Ask).unwrap().id.clone();
        let thread = workspace.assistant_thread_mut(Tab::Ask);
        thread.draft = "First draft".into();
        thread.excluded_context.insert("private".into());
        thread.selection_only = true;
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        let second = workspace.assistant_thread(Tab::Ask).unwrap();
        assert_ne!(second.id, first);
        assert_eq!(second.title, "New conversation 2");
        assert!(second.draft.is_empty());
        assert!(second.selection_only && second.excluded_context.contains("private"));
        let second_id = second.id.clone();
        workspace.update(Msg::SetAssistantSelectionOnly {
            tab: Tab::Ask,
            conversation_id: first.clone(),
            enabled: false,
        });
        assert!(workspace.assistant_thread(Tab::Ask).unwrap().selection_only);
        assert!(
            !workspace
                .assistant_thread_by_id_mut(Tab::Ask, &first)
                .unwrap()
                .selection_only
        );
        workspace.assistant_thread_mut(Tab::Ask).draft = "Second draft".into();
        let saved = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        reopened.restore_assistant_conversations(saved).unwrap();
        assert_eq!(reopened.assistant_thread(Tab::Ask).unwrap().id, second_id);
        assert_eq!(
            reopened.assistant_thread(Tab::Ask).unwrap().draft,
            "Second draft"
        );
        reopened.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: first,
        });
        assert_eq!(
            reopened.assistant_thread(Tab::Ask).unwrap().draft,
            "First draft"
        );
    }

    #[test]
    fn assistant_modes_share_a_conversation_and_clear_one_request_consent() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let thread = workspace.assistant_thread_mut(Tab::Ask);
        let id = thread.id.clone();
        thread.draft = "Keep this draft".into();
        thread.excluded_context.insert("private".into());
        thread.explicit_notes = Some(parchmint_ui_api::AssistantExplicitNotes::Project {
            project_revision: 0,
            tree_hash: [1; 32],
        });
        workspace.update(Msg::SelectAssistantTab(Tab::Research));
        let thread = workspace.assistant_thread(Tab::Research).unwrap();
        assert_eq!(thread.id, id);
        assert_eq!(thread.draft, "Keep this draft");
        assert!(thread.explicit_notes.is_none());
        assert!(thread.excluded_context.contains("private"));
        assert_eq!(
            workspace.assistant_conversation_choices(Tab::Check).len(),
            1
        );
        workspace.update(Msg::SelectAssistantTab(Tab::Check));
        assert_eq!(workspace.assistant_thread(Tab::Check).unwrap().id, id);
        assert_eq!(
            workspace.assistant_conversation_snapshot().threads[0].mode,
            parchmint_assistant_api::AssistantMode::Check
        );
    }

    #[test]
    fn interrupted_legacy_check_restores_as_ask_without_resending() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Research));
        let thread = workspace.assistant_thread_mut(Tab::Research);
        let id = thread.id.clone();
        thread.remember_interrupted("Check the scene".into(), Tab::Check);
        let saved = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        reopened.restore_assistant_conversations(saved).unwrap();
        reopened.update(Msg::RestoreAssistantRequest {
            conversation_id: id,
            index: 0,
        });
        assert_eq!(reopened.assistant_tab(), Tab::Ask);
        let thread = reopened.assistant_thread(Tab::Ask).unwrap();
        assert_eq!(thread.interrupted_modes, vec![Tab::Check]);
        assert_eq!(thread.draft, "Check the scene");
        assert!(thread.pending.is_none());
        assert!(thread.explicit_notes.is_none());
    }

    #[test]
    fn legacy_mode_conversations_are_all_preserved_in_one_list() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let mut saved = workspace.assistant_conversation_snapshot();
        let template = saved.threads[0].clone();
        for (id, mode) in [
            (
                "legacy-check",
                parchmint_assistant_api::AssistantMode::Check,
            ),
            (
                "legacy-web",
                parchmint_assistant_api::AssistantMode::Research,
            ),
        ] {
            let mut other = template.clone();
            other.id = id.into();
            other.mode = mode;
            other.draft = id.into();
            saved.threads.push(other);
        }
        workspace.restore_assistant_conversations(saved).unwrap();
        assert_eq!(workspace.assistant_conversation_choices(Tab::Ask).len(), 3);
        assert_eq!(
            workspace
                .assistant_conversation_snapshot()
                .threads
                .iter()
                .filter(|thread| thread.active)
                .count(),
            1
        );
        workspace.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: "legacy-web".into(),
        });
        assert_eq!(workspace.assistant_tab(), Tab::Research);
        assert_eq!(
            workspace.assistant_thread(Tab::Research).unwrap().draft,
            "legacy-web"
        );
    }

    #[test]
    fn notes_bridge_preserves_existing_draft_and_selection_boundary() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        workspace.assistant_thread_mut(Tab::Ask).draft = "My unfinished question".into();
        workspace.update(Msg::SelectAssistantTab(Tab::Notes));
        workspace.update(Msg::AskWithDocumentNotes);
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().draft,
            "My unfinished question"
        );
        assert!(
            workspace
                .assistant_thread(Tab::Ask)
                .unwrap()
                .pending
                .is_none()
        );
        workspace.assistant_thread_mut(Tab::Ask).selection_only = true;
        workspace.update(Msg::SelectAssistantTab(Tab::Notes));
        workspace.update(Msg::AskWithDocumentNotes);
        assert_eq!(workspace.assistant_tab(), Tab::Notes);
        assert!(workspace.assistant_thread(Tab::Ask).unwrap().selection_only);
    }

    #[test]
    fn account_connection_requires_a_known_registration_and_confirmation() {
        use super::ProjectMessage as Msg;
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace
            .assistant_settings_mut()
            .saved_profile
            .chatgpt_accounts
            .push(parchmint_preferences::ChatGptAccountRegistration {
                key: "account-one".into(),
                label: "Author · one".into(),
                registration: "{}".into(),
            });
        workspace.update(Msg::BeginChatGptAccountConnection("missing".into()));
        assert!(!workspace.assistant_settings().confirm_chatgpt);
        workspace.update(Msg::BeginChatGptAccountConnection("account-one".into()));
        assert!(workspace.assistant_settings().confirm_chatgpt);
        assert_eq!(
            workspace
                .assistant_settings()
                .pending_plan_account
                .as_deref(),
            Some("account-one")
        );
        workspace.update(Msg::CancelChatGptPlanConnection);
        workspace.update(Msg::BeginChatGptPlanConnection);
        assert!(
            workspace
                .assistant_settings()
                .pending_plan_account
                .is_none()
        );
    }

    #[test]
    fn clearing_plan_pause_never_replays_or_discards_a_request() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let thread = workspace.assistant_thread_mut(Tab::Ask);
        thread.draft = "Retained question".into();
        thread.error =
            Some(parchmint_assistant_api::AssistantError::PlanUsageLimitReached.to_string());
        workspace.clear_plan_pause_errors();
        let thread = workspace.assistant_thread(Tab::Ask).unwrap();
        assert_eq!(thread.draft, "Retained question");
        assert!(thread.pending.is_none());
        assert!(thread.error.is_none());
    }

    #[test]
    fn sign_in_is_cancelled_by_settings_edits_and_explicit_cancel() {
        use super::ProjectMessage as Msg;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let cancelled = Arc::new(AtomicBool::new(false));
        workspace.assistant_settings_mut().plan_cancel = Some(cancelled.clone());
        workspace.update(Msg::SetAssistantModel("different-model".into()));
        assert!(cancelled.load(Ordering::Acquire));
        let cancelled = Arc::new(AtomicBool::new(false));
        workspace.assistant_settings_mut().plan_cancel = Some(cancelled.clone());
        workspace.update(Msg::CancelChatGptPlanConnection);
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn legacy_global_research_preview_keeps_its_research_owner() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Research));
        let research_id = workspace
            .assistant_thread(Tab::Research)
            .unwrap()
            .id
            .clone();
        workspace.update(Msg::BeginManualResearchImport);
        let nonce = workspace.research_import().unwrap().nonce;
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        let mut snapshot = workspace.assistant_conversation_snapshot();
        let research = snapshot
            .threads
            .iter_mut()
            .find(|thread| thread.id == research_id)
            .unwrap();
        snapshot.research_import = research.research_import.take();
        workspace.restore_assistant_conversations(snapshot).unwrap();
        assert!(workspace.research_import().is_none());
        workspace.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: research_id,
        });
        assert_eq!(workspace.assistant_tab(), Tab::Research);
        assert_eq!(workspace.research_import().unwrap().nonce, nonce);
    }

    #[test]
    fn research_import_completion_stays_with_its_conversation() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Research));
        let first = workspace
            .assistant_thread(Tab::Research)
            .unwrap()
            .id
            .clone();
        workspace.update(Msg::BeginManualResearchImport);
        let nonce = workspace.research_import().unwrap().nonce;
        workspace.update(Msg::NewAssistantConversation(Tab::Research));
        workspace.update(Msg::BeginManualResearchImport);
        let second_nonce = workspace.research_import().unwrap().nonce;
        assert_ne!(nonce, second_nonce);
        workspace.complete_research_import(nonce, true);
        assert_eq!(workspace.research_import().unwrap().nonce, second_nonce);
        workspace.update(Msg::SelectAssistantConversation {
            tab: Tab::Research,
            id: first,
        });
        assert!(workspace.research_import().is_none());
    }

    #[test]
    fn reference_attachment_removes_the_entire_token_and_restores_the_byte_caret() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        use iced::widget::text_editor;
        for prefix in ["Remember ", "Résumé 猫 "] {
            let mut workspace =
                super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
            workspace.update(Msg::SelectAssistantTab(Tab::Ask));
            let input = format!("{prefix}@Beacon");
            let thread = workspace.assistant_thread_mut(Tab::Ask);
            thread.draft = input.clone();
            thread.draft_editor = text_editor::Content::with_text(&input);
            thread.draft_editor.move_to(text_editor::Cursor {
                position: text_editor::Position {
                    line: 0,
                    column: input.len(),
                },
                selection: None,
            });
            assert_eq!(
                workspace.assistant_reference_query(),
                Some((prefix.len()..input.len(), "beacon".into()))
            );
            workspace.update(Msg::MoveAssistantReference(1));
            workspace.update(Msg::MoveAssistantReference(-1));
            workspace.update(Msg::AttachAssistantReference("chapter-one".into()));
            let thread = workspace.assistant_thread(Tab::Ask).unwrap();
            assert_eq!(thread.draft, prefix);
            assert_eq!(thread.draft_editor.text(), prefix);
            assert_eq!(thread.draft_editor.cursor().position.column, prefix.len());
            assert!(thread.pinned_context.contains("chapter-one"));
        }
    }

    #[test]
    fn assistant_conversations_restore_without_resending_interrupted_requests() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let saved = parchmint_ui_api::AssistantConversationState {
            threads: vec![parchmint_ui_api::AssistantSavedThread {
                mode: parchmint_assistant_api::AssistantMode::Ask,
                id: "test-ask".into(),
                title: "Test".into(),
                auto_title: false,
                active: true,
                research_import: None,
                draft: "newer draft".into(),
                prompt_history: vec!["unfinished question".into()],
                turns: Vec::new(),
                note_proposal: Some("proposed note".into()),
                interrupted_prompts: vec!["unfinished question".into()],
                interrupted_modes: vec![parchmint_assistant_api::AssistantMode::Ask],
                pinned_context: Vec::new(),
                excluded_context: Vec::new(),
                context_scope: None,
                selection_only: false,
            }],
            ..Default::default()
        };
        workspace
            .restore_assistant_conversations(saved.clone())
            .unwrap();
        let thread = workspace
            .assistant_thread(super::AssistantDockTab::Ask)
            .unwrap();
        assert_eq!(thread.draft, "newer draft");
        assert_eq!(thread.interrupted_prompts, ["unfinished question"]);
        assert!(thread.pending.is_none());
        assert_eq!(workspace.assistant_conversation_snapshot(), saved);
    }

    #[test]
    fn explicit_note_scope_is_transient_and_owned_by_one_conversation() {
        use super::{
            AssistantDockTab as Tab, AssistantNotesChoice as Choice, ProjectMessage as Msg,
        };
        use parchmint_ui_api::AssistantExplicitNotes;
        let snapshot = parchmint_ui_api::ProjectSnapshot {
            project: parchmint_domain::Project::new(parchmint_domain::ProjectId::from_bytes(
                [0x5a; 16],
            )),
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = super::ProjectWorkspace::from_snapshot(&snapshot);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let first = workspace.assistant_thread(Tab::Ask).unwrap().id.clone();
        let expected = Some(AssistantExplicitNotes::Project {
            project_revision: workspace.project_revision(),
            tree_hash: workspace.assistant_note_tree_hash().unwrap(),
        });
        workspace.update(Msg::SetAssistantDraft {
            tab: Tab::Ask,
            conversation_id: first.clone(),
            value: "What should I remember?".into(),
        });
        workspace.update(Msg::SetAssistantNotes {
            conversation_id: first.clone(),
            choice: Choice::Project,
        });
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            expected
        );
        let saved = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_snapshot(&snapshot);
        reopened.restore_assistant_conversations(saved).unwrap();
        assert_eq!(
            reopened.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
        workspace.update(Msg::NewAssistantConversation(Tab::Ask));
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
        workspace.update(Msg::SelectAssistantConversation {
            tab: Tab::Ask,
            id: first.clone(),
        });
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
        workspace.update(Msg::SetAssistantDraft {
            tab: Tab::Ask,
            conversation_id: first.clone(),
            value: "A different question".into(),
        });
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
        workspace.update(Msg::SetAssistantNotes {
            conversation_id: first.clone(),
            choice: Choice::Project,
        });
        let node = workspace.explorer().root_ids()[0].to_owned();
        workspace.update(Msg::SetAssistantContextScope {
            tab: Tab::Ask,
            conversation_id: first.clone(),
            node: Some(node),
        });
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
        workspace.update(Msg::SetAssistantNotes {
            conversation_id: first.clone(),
            choice: Choice::Project,
        });
        workspace.update(Msg::SetAssistantSelectionOnly {
            tab: Tab::Ask,
            conversation_id: first.clone(),
            enabled: true,
        });
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
        workspace.update(Msg::SetAssistantNotes {
            conversation_id: first,
            choice: Choice::Project,
        });
        assert!(workspace.assistant_thread(Tab::Ask).unwrap().selection_only);
        assert_eq!(
            workspace.assistant_thread(Tab::Ask).unwrap().explicit_notes,
            None
        );
    }
    #[test]
    fn context_rules_are_exclusive_per_item_and_survive_reopening() {
        use super::{AssistantContextRule as Rule, AssistantDockTab as Tab, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let node = workspace.explorer().root_ids()[0].to_owned();
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        let conversation_id = workspace.assistant_thread(Tab::Ask).unwrap().id.clone();
        workspace.update(Msg::ToggleAssistantContextRule {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            node: node.clone(),
            rule: Rule::Pinned,
        });
        assert!(
            workspace
                .assistant_thread(Tab::Ask)
                .unwrap()
                .pinned_context
                .contains(&node)
        );
        workspace.update(Msg::ToggleAssistantContextRule {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            node: node.clone(),
            rule: Rule::Excluded,
        });
        workspace.update(Msg::SetAssistantContextScope {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            node: Some(node.clone()),
        });
        let thread = workspace.assistant_thread(Tab::Ask).unwrap();
        assert!(!thread.pinned_context.contains(&node));
        assert!(thread.excluded_context.contains(&node));
        let saved = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        reopened.restore_assistant_conversations(saved).unwrap();
        assert!(
            reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .excluded_context
                .contains(&node)
        );
        assert_eq!(
            reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .context_scope
                .as_deref(),
            Some(node.as_str())
        );
        reopened.update(Msg::SetAssistantSelectionOnly {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            enabled: true,
        });
        assert!(reopened.assistant_thread(Tab::Ask).unwrap().selection_only);
        assert!(
            reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .context_scope
                .is_none()
        );
        let selected_snapshot = reopened.assistant_conversation_snapshot();
        let mut selection_reopened =
            super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        selection_reopened
            .restore_assistant_conversations(selected_snapshot)
            .unwrap();
        assert!(
            selection_reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .selection_only
        );
        selection_reopened.update(Msg::SetAssistantContextScope {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            node: Some(node.clone()),
        });
        assert!(
            !selection_reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .selection_only
        );
        reopened.update(Msg::SetAssistantContextScope {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            node: None,
        });
        assert!(
            reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .context_scope
                .is_none()
        );
        reopened.update(Msg::ToggleAssistantContextRule {
            tab: Tab::Ask,
            conversation_id: conversation_id.clone(),
            node: node.clone(),
            rule: Rule::Excluded,
        });
        assert!(
            reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .excluded_context
                .is_empty()
        );
        reopened.update(Msg::ToggleAssistantContextRule {
            tab: Tab::Ask,
            conversation_id,
            node: "missing".into(),
            rule: Rule::Excluded,
        });
        assert!(
            reopened
                .assistant_thread(Tab::Ask)
                .unwrap()
                .excluded_context
                .is_empty()
        );
    }

    #[test]
    fn original_citation_freshness_uses_source_identity_and_hash() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let document = workspace
            .explorer
            .nodes
            .values()
            .find_map(|node| node.document_id.clone())
            .unwrap();
        let source_id = parchmint_domain::ResearchSourceId::from_bytes([17; 16]);
        workspace.research_originals.insert(
            document.clone(),
            vec![super::ResearchOriginalView {
                source_id,
                filename: "archive.txt".into(),
                sha256: [42; 32],
            }],
        );
        let mut passage = parchmint_assistant_api::ContextPassage {
            source_id: "S1".into(),
            document_id: document.clone(),
            document_revision: u64::MAX,
            section: parchmint_assistant_api::ProjectSection::Research,
            title: "Archive".into(),
            anchor: None,
            text: "Extracted source text".into(),
            original: Some(parchmint_assistant_api::OriginalSourceEvidence {
                source_id: parchmint_domain::encode_stable_id(source_id.as_bytes()),
                sha256: [42; 32],
                filename: "archive.txt".into(),
                source_url: None,
                retrieved_at_unix_seconds: 1,
                extractor: "utf8-text-v1".into(),
                segment: 1,
            }),
        };
        assert!(workspace.assistant_source_is_current(&passage));
        passage.original.as_mut().unwrap().sha256[0] ^= 1;
        assert!(!workspace.assistant_source_is_current(&passage));
        passage.original.as_mut().unwrap().sha256[0] ^= 1;
        workspace.research_originals.clear();
        assert!(!workspace.assistant_source_is_current(&passage));
    }
    #[test]
    fn clearing_conversation_requires_confirmation_and_keeps_draft() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let tab = super::AssistantDockTab::Ask;
        workspace.update(super::ProjectMessage::SelectAssistantTab(tab));
        let thread = workspace.assistant_thread_mut(tab);
        thread.draft = "keep this draft".into();
        thread.interrupted_prompts.push("old request".into());
        thread.note_proposal = Some("old proposal".into());
        workspace.update(super::ProjectMessage::ConfirmClearAssistant);
        assert_eq!(
            workspace
                .assistant_thread(tab)
                .unwrap()
                .interrupted_prompts
                .len(),
            1
        );
        workspace.update(super::ProjectMessage::BeginClearAssistant);
        workspace.update(super::ProjectMessage::ConfirmClearAssistant);
        let thread = workspace.assistant_thread(tab).unwrap();
        assert_eq!(thread.draft, "keep this draft");
        assert!(thread.interrupted_prompts.is_empty());
        assert!(thread.note_proposal.is_none());
    }
    #[test]
    fn assistant_history_save_status_reports_and_clears_failures() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        let tab = super::AssistantDockTab::Ask;
        workspace.update(super::ProjectMessage::SelectAssistantTab(tab));
        workspace
            .assistant_thread_mut(tab)
            .interrupted_prompts
            .push("old request".into());
        workspace.update(super::ProjectMessage::BeginClearAssistant);
        workspace.update(super::ProjectMessage::ConfirmClearAssistant);
        let conversation_id = workspace.assistant_thread(tab).unwrap().id.clone();
        workspace.update(super::ProjectMessage::SetAssistantDraft {
            tab,
            conversation_id,
            value: "new draft".into(),
        });
        workspace.set_assistant_history_check_pending(true);
        workspace.accept_assistant_history_status(Ok(true));
        assert!(workspace.assistant_history_check_pending());
        workspace.accept_assistant_history_status(Err("disk full".into()));
        assert!(!workspace.assistant_history_check_pending());
        assert_eq!(workspace.assistant_history_error(), Some("disk full"));
        let thread = workspace.assistant_thread(tab).unwrap();
        assert!(thread.interrupted_prompts.is_empty());
        assert_eq!(thread.draft, "new draft");
        workspace.set_assistant_history_check_pending(true);
        workspace.accept_assistant_history_status(Ok(true));
        assert_eq!(workspace.assistant_history_error(), Some("disk full"));
        workspace.accept_assistant_history_status(Ok(false));
        assert!(!workspace.assistant_history_check_pending());
        assert_eq!(workspace.assistant_history_error(), None);
    }

    fn workspace_with_ask_answer_for_research_note() -> super::ProjectWorkspace {
        use super::{AssistantDockTab as Tab, AssistantTurn, ProjectMessage as Msg};
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(Msg::SelectAssistantTab(Tab::Ask));
        workspace
            .assistant_thread_mut(Tab::Ask)
            .turns
            .push(AssistantTurn {
                mode: Tab::Ask,
                question: "Explain harbor tides".into(),
                result: parchmint_ui_api::AssistantWorkflowResult {
                    response: parchmint_assistant_api::AssistantResponse {
                        text: "# Harbor tides\nA generated explanation without web sources.".into(),
                        project_citations: Vec::new(),
                        unverified_project_citations: Vec::new(),
                        web_citations: Vec::new(),
                        tool_calls: Vec::new(),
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
                    history_document_ids: None,
                    notes_derived: false,
                    edit_proposal_target: None,
                },
            });
        workspace.update(Msg::SelectAssistantTab(Tab::Research));
        workspace
    }

    #[test]
    fn research_import_entry_points_preserve_edited_pending_and_uncertain_drafts() {
        use super::{AssistantDockTab as Tab, ProjectMessage as Msg};
        for (pending, uncertain) in [(false, false), (true, false), (false, true)] {
            for manual in [false, true] {
                let mut workspace = workspace_with_ask_answer_for_research_note();
                let conversation_id = workspace
                    .assistant_thread(Tab::Research)
                    .unwrap()
                    .id
                    .clone();
                let begin_answer = Msg::BeginResearchImport {
                    conversation_id,
                    turn: 0,
                };
                workspace.update(begin_answer.clone());
                workspace.update(Msg::SetResearchImportTitle("Edited note title".into()));
                let draft = workspace.research_import_mut().unwrap();
                draft.answer = "Keep my edited note body".into();
                draft.answer_editor = iced::widget::text_editor::Content::with_text(&draft.answer);
                draft.pending = pending;
                draft.uncertain = uncertain;
                draft.error = Some("Keep existing save status".into());
                let before = workspace.assistant_conversation_snapshot();
                let effects = workspace.update(if manual {
                    Msg::BeginManualResearchImport
                } else {
                    begin_answer
                });
                assert!(effects.is_empty());
                assert_eq!(workspace.assistant_conversation_snapshot(), before);
                let draft = workspace.research_import().unwrap();
                assert_eq!(draft.answer_editor.text(), "Keep my edited note body");
                assert_eq!((draft.pending, draft.uncertain), (pending, uncertain));
                assert_eq!(draft.error.as_deref(), Some("Keep existing save status"));
            }
        }
    }

    #[test]
    fn ask_answer_can_become_a_research_note_with_current_generation_timestamp() {
        use super::{AssistantDockTab as Tab, ProjectEffect, ProjectMessage as Msg};
        let mut workspace = workspace_with_ask_answer_for_research_note();
        let thread = workspace.assistant_thread(Tab::Research).unwrap();
        assert_eq!(thread.turns[0].mode, Tab::Ask);
        let conversation_id = thread.id.clone();
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        workspace.update(Msg::BeginResearchImport {
            conversation_id,
            turn: 0,
        });
        let finished_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let draft = workspace.research_import().unwrap();
        assert_eq!(draft.title, "Harbor tides");
        assert_eq!(draft.form, super::ResearchImportForm::Summary);
        assert!(draft.sources.is_empty());
        assert!(draft.retrieved_at > 0);
        assert!((started_at..=finished_at).contains(&draft.retrieved_at));
        let generated_at = draft.retrieved_at;
        let effects = workspace.update(Msg::ConfirmResearchImport);
        assert!(matches!(
            &effects[..],
            [ProjectEffect::ImportResearch { answer, sources, retrieved_at, .. }]
                if answer.contains("A generated explanation")
                    && sources.is_empty()
                    && *retrieved_at == generated_at
        ));
    }

    #[test]
    fn manual_original_import_requires_a_valid_url_and_emits_one_stable_action() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(super::ProjectMessage::BeginManualResearchImport);
        workspace.update(super::ProjectMessage::SetResearchImportTitle(
            "Archive".into(),
        ));
        workspace.update(super::ProjectMessage::SetResearchImportForm(
            super::ResearchImportForm::Original,
        ));
        workspace.update(super::ProjectMessage::SetResearchSourceUrl(
            "http://example.com/archive.pdf".into(),
        ));
        assert!(
            workspace
                .update(super::ProjectMessage::ConfirmResearchImport)
                .is_empty()
        );
        workspace.update(super::ProjectMessage::SetResearchSourceUrl(
            "https://example.com/archive.pdf".into(),
        ));
        let effects = workspace.update(super::ProjectMessage::ConfirmResearchImport);
        assert!(
            matches!(&effects[..], [super::ProjectEffect::ImportResearch { form: super::ResearchImportForm::Original, sources, .. }] if sources.len() == 1 && sources[0].url == "https://example.com/archive.pdf")
        );
        assert!(
            workspace
                .update(super::ProjectMessage::ConfirmResearchImport)
                .is_empty()
        );
    }

    #[test]
    fn restored_research_draft_never_repeats_an_interrupted_save_automatically() {
        let mut workspace = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        workspace.update(super::ProjectMessage::BeginManualResearchImport);
        workspace.update(super::ProjectMessage::SetResearchImportTitle(
            "Archive".into(),
        ));
        workspace.update(super::ProjectMessage::SetResearchSourceUrl(
            "https://example.com/archive.pdf".into(),
        ));
        workspace.update(super::ProjectMessage::SetResearchImportForm(
            super::ResearchImportForm::Original,
        ));
        let before = workspace.assistant_conversation_snapshot();
        let mut reopened = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        reopened
            .restore_assistant_conversations(before.clone())
            .unwrap();
        assert_eq!(reopened.assistant_conversation_snapshot(), before);
        let first = workspace.update(super::ProjectMessage::ConfirmResearchImport);
        let saved = workspace.assistant_conversation_snapshot();
        assert!(
            saved
                .threads
                .iter()
                .find_map(|thread| thread.research_import.as_ref())
                .unwrap()
                .commit_started
        );
        let mut recovered = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        recovered
            .restore_assistant_conversations(saved.clone())
            .unwrap();
        assert!(recovered.research_import().unwrap().uncertain);
        recovered.update(super::ProjectMessage::SetResearchSourceUrl(
            "https://example.com/other.pdf".into(),
        ));
        assert_eq!(
            recovered.research_import().unwrap().manual_url.as_deref(),
            Some("https://example.com/archive.pdf")
        );
        assert!(
            recovered
                .update(super::ProjectMessage::ConfirmResearchImport)
                .is_empty()
        );
        recovered.update(super::ProjectMessage::ResumeResearchImport);
        let retry = recovered.update(super::ProjectMessage::ConfirmResearchImport);
        assert_eq!(first, retry);
        let mut changed = super::ProjectWorkspace::from_fixture(super::ProjectFixture::Explorer);
        changed.restore_assistant_conversations(saved).unwrap();
        changed.update(super::ProjectMessage::ResumeResearchImport);
        changed.update(super::ProjectMessage::SetResearchSourceUrl(
            "https://example.com/other.pdf".into(),
        ));
        let changed_effect = changed.update(super::ProjectMessage::ConfirmResearchImport);
        assert_ne!(first, changed_effect);
        let [
            super::ProjectEffect::ImportResearch {
                nonce: first_nonce, ..
            },
        ] = &first[..]
        else {
            panic!("first import")
        };
        let [
            super::ProjectEffect::ImportResearch {
                nonce: changed_nonce,
                ..
            },
        ] = &changed_effect[..]
        else {
            panic!("changed import")
        };
        assert_ne!(first_nonce, changed_nonce);
    }
    use super::*;

    #[test]
    fn explorer_view_build_cost_tracks_expanded_rows() {
        let mut visible = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        for index in 0..200 {
            let id = format!("bulk-document-{index}");
            visible.explorer.nodes.insert(
                id.clone(),
                HierarchyNode::new(
                    &id,
                    &format!("Bulk document {index}"),
                    "manuscript",
                    Some("manuscript"),
                    HierarchyNodeKind::Document,
                ),
            );
            visible
                .explorer
                .nodes
                .get_mut("manuscript")
                .expect("fixture root")
                .children
                .push(id);
        }
        let mut collapsed = visible.clone();
        collapsed.explorer.expanded.remove("manuscript");
        let theme = crate::design_tokens::ParchMintTheme::new(
            parchmint_preferences::ResolvedAppearance::Light,
        );
        assert_eq!(visible.explorer.rows().len(), 207);
        assert_eq!(
            visible
                .explorer
                .rows()
                .into_iter()
                .filter(|row| visible.explorer.ancestors_are_expanded(row.id))
                .count(),
            207
        );
        assert_eq!(
            collapsed
                .explorer
                .rows()
                .into_iter()
                .filter(|row| collapsed.explorer.ancestors_are_expanded(row.id))
                .count(),
            3
        );
        if std::env::var_os("PARCHMINT_MEASURE_EXPLORER").is_some() {
            for (label, workspace) in [("visible", &visible), ("collapsed", &collapsed)] {
                let started = std::time::Instant::now();
                for _ in 0..100 {
                    std::hint::black_box(crate::iced_project_surface::explorer_rail_with_rename(
                        workspace, theme, true, 720.0,
                    ));
                }
                eprintln!(
                    "EXPLORER {label}_view_build_100_ms={:.3}",
                    started.elapsed().as_secs_f64() * 1_000.0,
                );
            }
        }
    }

    #[test]
    fn explorer_row_window_tracks_scroll_disclosure_and_rename_mounting() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        for index in 0..200 {
            let id = format!("bulk-document-{index}");
            workspace.explorer.nodes.insert(
                id.clone(),
                HierarchyNode::new(
                    &id,
                    &format!("Bulk document {index}"),
                    "manuscript",
                    Some("manuscript"),
                    HierarchyNodeKind::Document,
                ),
            );
            workspace
                .explorer
                .nodes
                .get_mut("manuscript")
                .expect("fixture root")
                .children
                .push(id);
        }

        let first = workspace.explorer.visible_row_window(0.0, 120.0, false);
        assert_eq!(first.rows.len(), 18);
        assert_eq!(first.rows.first().map(|row| row.id), Some("manuscript"));
        assert_eq!(first.top_padding, 0.0);
        assert_eq!(first.bottom_padding, 189.0 * EXPLORER_ROW_EXTENT);

        let middle = workspace.explorer.visible_row_window(3_000.0, 120.0, false);
        assert_eq!(middle.rows.len(), 18);
        assert_eq!(
            middle.rows.first().map(|row| row.id),
            Some("bulk-document-90")
        );
        assert_eq!(middle.top_padding, 95.0 * EXPLORER_ROW_EXTENT);
        assert_eq!(middle.bottom_padding, 94.0 * EXPLORER_ROW_EXTENT);

        let full = workspace.explorer.visible_row_window(3_000.0, 120.0, true);
        assert_eq!(full.rows.len(), 207);
        assert_eq!(full.top_padding, 0.0);
        assert_eq!(full.bottom_padding, 0.0);

        workspace.explorer.expanded.remove("manuscript");
        let collapsed = workspace.explorer.visible_row_window(3_000.0, 120.0, false);
        assert_eq!(
            collapsed.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            ["manuscript", "research", "research-notes"]
        );
        assert_eq!(collapsed.top_padding, 0.0);
        assert_eq!(collapsed.bottom_padding, 0.0);

        assert_eq!(
            workspace.explorer.window_range(0.0, 720.0),
            workspace.explorer.window_range(30.0, 720.0)
        );
        assert_ne!(
            workspace.explorer.window_range(0.0, 720.0),
            workspace.explorer.window_range(300.0, 720.0)
        );
        let cached_counts = Rc::clone(&workspace.cards().word_counts);
        workspace.update(ProjectMessage::SetExplorerViewport {
            offset: 30.0,
            height: 720.0,
        });
        assert_eq!(workspace.explorer_scroll_offset(), 30.0);
        assert!(Rc::ptr_eq(&cached_counts, &workspace.cards().word_counts));
        workspace.update(ProjectMessage::SetExplorerViewport {
            offset: 300.0,
            height: 720.0,
        });
        assert_eq!(workspace.explorer_scroll_offset(), 300.0);
        assert!(Rc::ptr_eq(&cached_counts, &workspace.cards().word_counts));
    }

    #[test]
    fn explorer_surface_mounts_scrolled_drag_targets_and_rename_reveal() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        for index in 0..200 {
            let id = format!("bulk-document-{index}");
            workspace.explorer.nodes.insert(
                id.clone(),
                HierarchyNode::new(
                    &id,
                    &format!("Bulk document {index}"),
                    "manuscript",
                    Some("manuscript"),
                    HierarchyNodeKind::Document,
                ),
            );
            workspace
                .explorer
                .nodes
                .get_mut("manuscript")
                .expect("fixture root")
                .children
                .push(id);
        }
        let theme = crate::design_tokens::ParchMintTheme::new(
            parchmint_preferences::ResolvedAppearance::Light,
        );
        let target = |id: &str| crate::harness_target::explorer_row_id(id);
        let mut initial =
            iced_test::Simulator::<crate::iced_project_surface::ProjectSurfaceMessage>::with_size(
                iced::Settings::default(),
                iced::Size::new(320.0, 720.0),
                crate::iced_project_surface::explorer_rail_with_rename(
                    &workspace, theme, true, 720.0,
                ),
            );
        assert!(initial.find(target("manuscript")).is_ok());
        assert!(initial.find(target("bulk-document-199")).is_err());
        drop(initial);

        workspace.update(ProjectMessage::SetExplorerViewport {
            offset: 6_000.0,
            height: 300.0,
        });
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "bulk-document-199".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        let mut scrolled =
            iced_test::Simulator::<crate::iced_project_surface::ProjectSurfaceMessage>::with_size(
                iced::Settings::default(),
                iced::Size::new(320.0, 720.0),
                crate::iced_project_surface::explorer_rail_with_rename(
                    &workspace, theme, true, 720.0,
                ),
            );
        assert!(scrolled.find(target("bulk-document-199")).is_ok());
        assert!(scrolled.find(target("bulk-document-10")).is_err());
        let mounted_y = scrolled
            .find(target("bulk-document-199"))
            .expect("scrolled row")
            .bounds()
            .y;
        drop(scrolled);

        workspace.update(ProjectMessage::CancelHierarchyDrag);
        workspace.update(ProjectMessage::BeginHierarchyRename(
            "bulk-document-10".to_owned(),
        ));
        let mut renaming =
            iced_test::Simulator::<crate::iced_project_surface::ProjectSurfaceMessage>::with_size(
                iced::Settings::default(),
                iced::Size::new(320.0, 720.0),
                crate::iced_project_surface::explorer_rail_with_rename(
                    &workspace, theme, true, 720.0,
                ),
            );
        assert!(renaming.find(target("bulk-document-10")).is_ok());
        assert_eq!(
            renaming
                .find(target("bulk-document-199"))
                .expect("same row during rename")
                .bounds()
                .y,
            mounted_y,
            "renaming must not shift the Explorer scroll position",
        );
        assert!(
            renaming
                .find(crate::iced_project_surface::hierarchy_rename_input_id(
                    "bulk-document-10"
                ))
                .expect("rename input")
                .bounds()
                .height
                <= EXPLORER_ROW_EXTENT
        );
    }

    #[test]
    fn overview_metadata_edits_preserve_lines_and_selection_across_updates() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace
            .settings
            .metadata_definitions
            .get_mut("field-17")
            .unwrap()
            .text_kind = MetadataFieldTextKind::Multiline;
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".into(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SetMetadataValue {
            node_id: "chapter-one".into(),
            field_id: "field-17".into(),
            value: String::new(),
        });
        for action in [
            text_editor::Edit::Insert('A'),
            text_editor::Edit::Enter,
            text_editor::Edit::Insert('B'),
        ] {
            workspace.update(ProjectMessage::EditMetadata {
                node_id: "chapter-one".into(),
                field_id: "field-17".into(),
                action: text_editor::Action::Edit(action),
            });
        }
        assert_eq!(
            workspace
                .inspector()
                .metadata_value("chapter-one", "field-17"),
            Some("A\nB")
        );
        workspace.sync_metadata_editors();
        workspace.update(ProjectMessage::EditMetadata {
            node_id: "chapter-one".into(),
            field_id: "field-17".into(),
            action: text_editor::Action::Edit(text_editor::Edit::Insert('C')),
        });
        assert_eq!(
            workspace
                .inspector()
                .metadata_value("chapter-one", "field-17"),
            Some("A\nBC")
        );
        workspace
            .settings
            .metadata_definitions
            .get_mut("field-17")
            .unwrap()
            .text_kind = MetadataFieldTextKind::SingleLine;
        workspace.update(ProjectMessage::EditMetadata {
            node_id: "chapter-one".into(),
            field_id: "field-17".into(),
            action: text_editor::Action::Edit(text_editor::Edit::Enter),
        });
        assert!(
            !workspace
                .inspector()
                .metadata_value("chapter-one", "field-17")
                .unwrap()
                .contains('\n')
        );
    }

    #[test]
    fn style_property_drafts_survive_snapshots_and_only_commit_complete_values() {
        let snapshot = ProjectSnapshot {
            project: Project::new(parchmint_domain::ProjectId::from_bytes([7; 16])),
            documents: Vec::new(),
            document_summaries: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = ProjectWorkspace::from_snapshot(&snapshot);
        let id = stable_id_string(StyleCatalog::body_id().as_bytes());
        let property = StyleProperty::FontSizePoints;
        for value in ["1", "12", "12.", "12.5"] {
            assert!(
                workspace
                    .update(ProjectMessage::EditStyleProperty {
                        style_id: id.clone(),
                        property,
                        value: value.into(),
                    })
                    .is_empty()
            );
            workspace.reconcile_snapshot(&snapshot);
            assert_eq!(
                workspace.settings().style_property_draft(&id, property),
                Some(value)
            );
            assert_eq!(
                workspace
                    .settings()
                    .style(&id)
                    .unwrap()
                    .properties
                    .font_size_points,
                None
            );
        }
        let effects = workspace.update(ProjectMessage::SetStyleProperty {
            style_id: id.clone(),
            property,
            value: "12.5".into(),
        });
        assert!(
            matches!(effects.as_slice(), [ProjectEffect::UpsertStyle(style)]
            if style.properties.font_size_points == Some(12.5))
        );
        assert_eq!(
            workspace.settings().style_property_draft(&id, property),
            None
        );
        assert!(
            workspace
                .update(ProjectMessage::SetStyleProperty {
                    style_id: id,
                    property,
                    value: "12.5".into(),
                })
                .is_empty(),
            "unchanged values must not save again"
        );
    }

    #[test]
    fn invalid_style_property_keeps_the_draft_and_previous_value() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::SettingsAppearance);
        let id = stable_id_string(StyleCatalog::body_id().as_bytes());
        let property = StyleProperty::FontSizePoints;
        workspace.update(ProjectMessage::EditStyleProperty {
            style_id: id.clone(),
            property,
            value: "12..5".into(),
        });
        assert!(
            workspace
                .update(ProjectMessage::SetStyleProperty {
                    style_id: id.clone(),
                    property,
                    value: "12..5".into(),
                })
                .is_empty()
        );
        assert_eq!(
            workspace.settings().style_property_draft(&id, property),
            Some("12..5")
        );
        assert_eq!(
            workspace
                .settings()
                .style(&id)
                .unwrap()
                .properties
                .font_size_points,
            None
        );
        assert!(workspace.modal().is_some());
    }

    #[test]
    fn document_breadcrumb_follows_the_hierarchy_not_current_selection() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-two".to_owned(),
            gesture: SelectionGesture::Replace,
        });

        assert_eq!(
            workspace.explorer().breadcrumb_for_document("chapter-one"),
            Some(vec!["Manuscript", "Part One", "Chapter One"])
        );
        assert_eq!(
            workspace.explorer().breadcrumb_for_document("missing"),
            None
        );
    }

    #[test]
    fn active_editor_breadcrumbs_follow_each_panes_active_document() {
        let workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let breadcrumbs = workspace.active_editor_breadcrumbs();

        assert_eq!(
            breadcrumbs.get(&EditorPane::Primary),
            Some(&vec![
                "Manuscript".to_owned(),
                "Part One".to_owned(),
                "Chapter One".to_owned(),
            ])
        );
        assert_eq!(
            breadcrumbs.get(&EditorPane::Companion),
            Some(&vec![
                "Manuscript".to_owned(),
                "Part One".to_owned(),
                "Chapter Two".to_owned(),
            ])
        );
    }

    #[test]
    fn metadata_field_creation_stays_local_until_a_nonempty_name_is_confirmed() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let original_count = workspace.settings().metadata_fields().len();

        assert!(
            workspace
                .update(ProjectMessage::CreateMetadataField)
                .is_empty()
        );
        assert_eq!(
            workspace.settings().selected_detail(),
            Some(&SettingsDetail::NewMetadataField)
        );
        assert_eq!(workspace.settings().new_metadata_field_label(), Some(""));
        assert_eq!(workspace.settings().metadata_fields().len(), original_count);

        assert!(
            workspace
                .update(ProjectMessage::SetNewMetadataFieldLabel("  ".to_owned()))
                .is_empty()
        );
        assert!(
            workspace
                .update(ProjectMessage::CommitNewMetadataField)
                .is_empty()
        );
        assert_eq!(workspace.settings().metadata_fields().len(), original_count);

        workspace.update(ProjectMessage::SetNewMetadataFieldLabel(
            "Timeline".to_owned(),
        ));
        let effects = workspace.update(ProjectMessage::CommitNewMetadataField);
        assert_eq!(
            workspace.settings().metadata_fields().len(),
            original_count + 1
        );
        assert!(matches!(
            effects.as_slice(),
            [ProjectEffect::UpsertMetadataField(definition)] if definition.label == "Timeline"
        ));
    }

    #[test]
    fn contextual_metadata_manager_survives_nested_confirmation_and_closes_after_reverting() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Metadata));
        workspace.update(ProjectMessage::CreateMetadataField);
        workspace.update(ProjectMessage::SetNewMetadataFieldLabel("Viewpoint".into()));
        let effects = workspace.update(ProjectMessage::CommitNewMetadataField);
        assert!(
            effects.is_empty(),
            "dialog edits must not write the project"
        );
        let [ProjectEffect::UpsertMetadataField(definition)] =
            workspace.settings_effects.as_slice()
        else {
            panic!("new metadata field");
        };
        assert!(!definition.visible_on_cards);
        let id = workspace.settings.metadata_order.last().unwrap().clone();
        workspace.update(ProjectMessage::RequestDeleteMetadataField(id.clone()));
        assert!(matches!(
            workspace.modal(),
            Some(ProjectModal::DeleteMetadataField { .. })
        ));
        workspace.update(ProjectMessage::DismissModal);
        assert_eq!(
            workspace.modal(),
            Some(ProjectModal::ManageSettings(SettingsCategory::Metadata))
        );
        assert!(workspace.settings.metadata_definitions.contains_key(&id));
        workspace.update(ProjectMessage::RequestDeleteMetadataField(id));
        assert!(
            workspace
                .update(ProjectMessage::ConfirmDeleteMetadataField)
                .is_empty()
        );
        assert!(matches!(
            workspace.settings_effects.last(),
            Some(ProjectEffect::DeleteMetadataField(_))
        ));
        assert_eq!(
            workspace.modal(),
            Some(ProjectModal::ManageSettings(SettingsCategory::Metadata))
        );
        workspace.update(ProjectMessage::DismissModal);
        assert!(!workspace.settings_cancel_pending);
        assert_eq!(workspace.modal(), None);
        assert!(workspace.settings_effects.is_empty());
    }

    #[test]
    fn settings_dialog_save_and_cancel_are_transactional() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let before = workspace.settings.style_definitions.clone();
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Styles));
        assert!(workspace.update(ProjectMessage::CreateStyle).is_empty());
        assert_eq!(workspace.settings.style_definitions.len(), before.len() + 1);
        workspace.update(ProjectMessage::DismissModal);
        assert!(workspace.settings_cancel_pending);
        workspace.update(ProjectMessage::KeepEditingSettings);
        assert!(!workspace.settings_cancel_pending);
        assert_eq!(workspace.settings.style_definitions.len(), before.len() + 1);
        workspace.update(ProjectMessage::DismissModal);
        workspace.update(ProjectMessage::ConfirmDiscardSettings);
        assert_eq!(workspace.settings.style_definitions, before);
        assert!(workspace.settings_effects.is_empty());
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Styles));
        workspace.update(ProjectMessage::CreateStyle);
        assert!(matches!(
            workspace
                .update(ProjectMessage::SaveSettingsManager)
                .as_slice(),
            [ProjectEffect::UpsertStyle(_)]
        ));
        assert_eq!(workspace.modal(), None);
    }

    #[test]
    fn cancelling_unchanged_settings_closes_without_a_discard_prompt() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Styles));
        workspace.update(ProjectMessage::DismissModal);
        assert_eq!(workspace.modal(), None);
        assert!(!workspace.settings_cancel_pending);

        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Metadata));
        workspace.update(ProjectMessage::CreateMetadataField);
        workspace.update(ProjectMessage::DismissModal);
        assert_eq!(workspace.modal(), None);
        assert!(!workspace.settings_cancel_pending);
    }

    #[test]
    fn empty_hidden_metadata_does_not_offer_card_expansion() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        for field in workspace.settings.metadata_definitions.values_mut() {
            field.visible_on_cards = true;
        }
        workspace
            .settings
            .metadata_definitions
            .get_mut("field-17")
            .unwrap()
            .visible_on_cards = false;
        workspace
            .metadata_values
            .remove(&("chapter-one".into(), "field-17".into()));
        let cards = workspace.cards();
        let card = cards.item("chapter-one").unwrap();
        assert!(!card.has_hidden_metadata);
        assert!(!card.needs_expansion(800.0));
        workspace
            .metadata_values
            .insert(("chapter-one".into(), "field-17".into()), "Mara".into());
        assert!(
            workspace
                .cards()
                .item("chapter-one")
                .unwrap()
                .needs_expansion(800.0)
        );
    }

    #[test]
    fn moving_a_metadata_field_to_hidden_only_removes_it_from_collapsed_cards() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Metadata));
        workspace.update(ProjectMessage::BeginMetadataFieldDrag("field-17".into()));
        workspace.update(ProjectMessage::SetMetadataFieldDragTarget(Some((2, false))));
        workspace.update(ProjectMessage::CommitMetadataFieldDrag);

        assert!(!workspace.settings.metadata_definitions["field-17"].visible_on_cards);
        let card = workspace
            .cards()
            .items()
            .into_iter()
            .find(|item| item.node_id == "chapter-one")
            .unwrap();
        assert!(card.has_hidden_metadata);
        assert!(
            !card
                .editable_metadata
                .iter()
                .any(|(label, _)| *label == "Point of view")
        );

        workspace.update(ProjectMessage::ToggleCardDetails("chapter-one".into()));
        let card = workspace
            .cards()
            .items()
            .into_iter()
            .find(|item| item.node_id == "chapter-one")
            .unwrap();
        assert!(
            card.editable_metadata
                .iter()
                .any(|(label, _)| *label == "Point of view")
        );

        workspace.update(ProjectMessage::ToggleCardDetails("chapter-one".into()));
        workspace.update(ProjectMessage::BeginMetadataFieldDrag("field-17".into()));
        workspace.update(ProjectMessage::SetMetadataFieldDragTarget(Some((0, true))));
        workspace.update(ProjectMessage::CommitMetadataFieldDrag);
        assert!(workspace.settings.metadata_definitions["field-17"].visible_on_cards);
        let card = workspace
            .cards()
            .items()
            .into_iter()
            .find(|item| item.node_id == "chapter-one")
            .unwrap();
        assert!(
            card.editable_metadata
                .iter()
                .any(|(label, _)| *label == "Point of view")
        );
    }

    #[test]
    fn metadata_drag_inserts_before_or_after_the_indicated_field() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Metadata));
        for label in ["Setting", "Draft status"] {
            workspace.update(ProjectMessage::CreateMetadataField);
            workspace.update(ProjectMessage::SetNewMetadataFieldLabel(label.into()));
            workspace.update(ProjectMessage::CommitNewMetadataField);
        }
        let initial = workspace.settings.metadata_order.clone();
        assert!(initial.len() >= 3);

        workspace.update(ProjectMessage::BeginMetadataFieldDrag(initial[0].clone()));
        workspace.update(ProjectMessage::SetMetadataFieldDragTarget(Some((2, false))));
        workspace.update(ProjectMessage::CommitMetadataFieldDrag);
        let mut after_first = initial.clone();
        after_first.swap(0, 1);
        assert_eq!(workspace.settings.metadata_order, after_first);
        assert!(!workspace.settings.metadata_definitions[&initial[0]].visible_on_cards);

        let last = initial.last().unwrap().clone();
        workspace.update(ProjectMessage::BeginMetadataFieldDrag(last.clone()));
        workspace.update(ProjectMessage::SetMetadataFieldDragTarget(Some((1, true))));
        workspace.update(ProjectMessage::CommitMetadataFieldDrag);
        after_first.pop();
        after_first.insert(1, last.clone());
        assert_eq!(workspace.settings.metadata_order, after_first);
        assert!(workspace.settings.metadata_definitions[&last].visible_on_cards);
    }

    #[test]
    fn unchanged_card_preview_and_settings_modal_keep_the_measured_grid() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.cards().viewport_window(3, 900.0, 700.0);
        let cached = workspace
            .cards_grid_cache
            .borrow()
            .as_ref()
            .unwrap()
            .1
            .clone();
        workspace.update(ProjectMessage::ManageSettings(SettingsCategory::Styles));
        workspace.update(ProjectMessage::DismissModal);
        assert!(Rc::ptr_eq(
            &cached,
            &workspace.cards_grid_cache.borrow().as_ref().unwrap().1
        ));

        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "chapter-one".into(),
            grab_offset: Point::new(8.0, 8.0),
            width: 300.0,
        });
        workspace.cards().viewport_window(3, 900.0, 700.0);
        let cached = workspace
            .cards_grid_cache
            .borrow()
            .as_ref()
            .unwrap()
            .1
            .clone();
        let destination = Some(DragDestination::BeforeSibling("chapter-two".into()));
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: destination.clone(),
        });
        workspace.cards().viewport_window(3, 900.0, 700.0);
        let preview_cache = workspace
            .cards_grid_cache
            .borrow()
            .as_ref()
            .unwrap()
            .1
            .clone();
        assert!(!Rc::ptr_eq(&cached, &preview_cache));
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination,
        });
        assert!(Rc::ptr_eq(
            &preview_cache,
            &workspace.cards_grid_cache.borrow().as_ref().unwrap().1
        ));
    }

    #[test]
    fn cancelling_metadata_field_creation_does_not_change_settings() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let original_count = workspace.settings().metadata_fields().len();

        workspace.update(ProjectMessage::CreateMetadataField);
        workspace.update(ProjectMessage::SetNewMetadataFieldLabel(
            "Discard me".to_owned(),
        ));
        assert!(
            workspace
                .update(ProjectMessage::CancelNewMetadataField)
                .is_empty()
        );

        assert_eq!(workspace.settings().metadata_fields().len(), original_count);
        assert_eq!(workspace.settings().selected_detail(), None);
        assert_eq!(workspace.settings().new_metadata_field_label(), None);
    }

    #[test]
    fn creating_a_sibling_uses_the_selected_document_parent() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });

        assert_eq!(workspace.explorer_creation_parent_id(), Some("part-one"));

        assert!(
            workspace
                .update(ProjectMessage::RequestCreateHierarchy {
                    parent_id: "part-one".into(),
                    kind: HierarchyItemKind::Document
                })
                .is_empty()
        );
        assert_eq!(
            workspace.hierarchy_rename(),
            Some((CREATION_DRAFT_ID, "Untitled"))
        );
        assert_eq!(
            workspace.update(ProjectMessage::CommitHierarchyRename),
            [ProjectEffect::CreateHierarchy {
                parent_id: "part-one".into(),
                kind: HierarchyItemKind::Document,
                title: "Untitled".into()
            }]
        );
    }

    #[test]
    fn overview_section_changes_only_through_its_own_switch() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::SetCardsScroll(400.0));
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "research".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        assert_eq!(workspace.cards().section_id(), "manuscript");
        assert_eq!(workspace.cards_scroll_offset, 400.0);
        workspace.update(ProjectMessage::SetCardsSection("research".into()));
        assert_eq!(workspace.cards().section_id(), "research");
        assert_eq!(workspace.cards_scroll_offset, 0.0);
        assert_eq!(workspace.explorer_creation_parent_id(), Some("research"));
    }

    #[test]
    fn persistence_revision_advances_without_reconciling_live_presentation() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let initial = workspace.project_revision();

        workspace.accept_persisted_revision(initial + 2);
        workspace.accept_persisted_revision(initial + 1);

        assert_eq!(workspace.project_revision(), initial + 2);
    }

    #[test]
    fn editor_dirty_state_does_not_repurpose_the_project_revision() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let initial = workspace.project_revision();

        workspace.update(ProjectMessage::MarkEditorDirty);

        assert_eq!(workspace.project_revision(), initial);
        assert_eq!(
            workspace.save().state(),
            SaveState::Dirty {
                current_revision: initial
            }
        );
    }

    fn history_row(
        checkpoint_id: &str,
        category: HistoryCheckpointCategory,
        name: Option<&str>,
        affected_document_ids: Vec<&str>,
    ) -> HistoryCheckpointRow {
        HistoryCheckpointRow {
            checkpoint_id: checkpoint_id.to_owned(),
            sequence: 7,
            category,
            affected_document_ids: affected_document_ids
                .into_iter()
                .map(str::to_owned)
                .collect(),
            name: name.map(str::to_owned),
            recorded_at_unix_millis: Some(1_725_000_000_000),
        }
    }

    #[test]
    fn history_projects_category_name_and_document_summary_without_ids() {
        let workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        let row = &workspace.history().checkpoints()[0];

        assert_eq!(row.label(), "Draft Two");
        assert_eq!(row.affected_summary(), "1 document");
        assert_eq!(row.recorded_at_unix_millis(), Some(1_725_000_000_000));
        assert_eq!(row.category, HistoryCheckpointCategory::NamedSnapshot);
        assert_eq!(row.affected_document_ids.len(), 1);
        assert_eq!(
            HistoryCheckpointCategory::Restoration.label(),
            "Restoration"
        );
    }

    #[test]
    fn history_timeline_groups_persisted_writing_sessions_without_faking_legacy_dates() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        workspace.history.checkpoints = vec![
            HistoryCheckpointRow {
                checkpoint_id: "latest".to_owned(),
                sequence: 5,
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: Some(1_704_157_200_000),
            },
            HistoryCheckpointRow {
                checkpoint_id: "same-session".to_owned(),
                sequence: 4,
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: Some(1_704_156_000_000),
            },
            HistoryCheckpointRow {
                checkpoint_id: "earlier-session".to_owned(),
                sequence: 3,
                category: HistoryCheckpointCategory::ExplicitSave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: Some(1_704_153_000_000),
            },
            HistoryCheckpointRow {
                checkpoint_id: "legacy".to_owned(),
                sequence: 2,
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: None,
            },
            HistoryCheckpointRow {
                checkpoint_id: "older-legacy".to_owned(),
                sequence: 1,
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: None,
            },
        ];

        assert_eq!(
            workspace.history().timeline_heading("latest"),
            Some(writing_session_label(1_704_157_200_000))
        );
        assert_eq!(workspace.history().timeline_heading("same-session"), None);
        assert_eq!(
            workspace.history().timeline_heading("earlier-session"),
            Some(writing_session_label(
                workspace.history.checkpoints[2]
                    .recorded_at_unix_millis
                    .unwrap()
            ))
        );
        assert_eq!(
            workspace.history().timeline_heading("legacy"),
            Some("Earlier versions".to_owned())
        );
        assert_eq!(workspace.history().timeline_heading("older-legacy"), None);
    }

    #[test]
    fn history_word_diff_preserves_unchanged_words_between_separate_edits() {
        use HistoryComparisonSpanKind::{Added, Removed, Unchanged};
        let (before, after) = modified_history_spans(
            "The blue house beside the quiet river.",
            "The green house beside the wild river.",
        );
        assert_eq!(
            before,
            vec![
                history_span(Unchanged, "The "),
                history_span(Removed, "blue"),
                history_span(Unchanged, " house beside the "),
                history_span(Removed, "quiet"),
                history_span(Unchanged, " river."),
            ]
        );
        assert_eq!(
            after,
            vec![
                history_span(Unchanged, "The "),
                history_span(Added, "green"),
                history_span(Unchanged, " house beside the "),
                history_span(Added, "wild"),
                history_span(Unchanged, " river."),
            ]
        );
    }

    #[test]
    fn history_word_diff_preserves_unicode_spacing_and_word_counts() {
        for (before, after) in [
            ("“Café,” she said.", "“Café!” she said."),
            ("She\t waited.", "She waited patiently."),
            ("你好，世界。", "你好，朋友。"),
        ] {
            let (before_spans, after_spans) = modified_history_spans(before, after);
            for (original, spans) in [(before, before_spans), (after, after_spans)] {
                assert_eq!(
                    spans
                        .iter()
                        .map(|span| span.text.as_str())
                        .collect::<String>(),
                    original
                );
                assert_eq!(
                    comparison_line_word_count(&HistoryComparisonTextLine {
                        line_number: 1,
                        spans,
                    }),
                    original.split_whitespace().count()
                );
            }
        }
    }

    #[test]
    fn history_comparison_projects_numbered_rows_and_changed_spans_from_loaded_semantics() {
        fn semantic(lines: &[&str]) -> SemanticDocument {
            SemanticDocument::new(
                lines
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        parchmint_editor_api::SemanticBlock::new(
                            parchmint_editor_api::BlockId::from_bytes([index as u8; 16]),
                            parchmint_editor_api::SemanticBlockKind::Paragraph,
                            None,
                            *text,
                            Vec::new(),
                        )
                    })
                    .collect(),
            )
        }

        let preview = HistoryPreviewData {
            checkpoint: history_row(
                "checkpoint-7",
                HistoryCheckpointCategory::Autosave,
                None,
                vec!["chapter-one"],
            ),
            resource_paths: vec!["documents/chapter-one.html".to_owned()],
            project_changes: None,
            document: Some(HistoryDocumentPreview {
                document_id: "chapter-one".to_owned(),
                canonical_path: "documents/chapter-one.html".to_owned(),
                semantic: semantic(&["The blue house", "Keep", "Remove me"]),
            }),
        };
        let current = HistoryCurrentDocument {
            document_id: "chapter-one".to_owned(),
            title: "Chapter One".to_owned(),
            body: "<p>The green house</p><p>Keep</p><p>Added one</p><p>Added two</p>".to_owned(),
            semantic: semantic(&["The green house", "Keep", "Added one", "Added two"]),
        };
        let comparison = compare_history_documents(
            &preview.checkpoint.checkpoint_id,
            preview.document.as_ref().expect("checkpoint document"),
            &current,
        );
        let history = HistoryState {
            preview: Some(preview),
            current_document: Some(current),
            comparison: Some(comparison),
            ..HistoryState::default()
        };

        let comparison = history.comparison().expect("same document is comparable");
        assert_eq!(comparison.checkpoint_id, "checkpoint-7");
        assert_eq!(comparison.document_title, "Chapter One");
        assert_eq!(
            comparison.change_summary(),
            HistoryChangeSummary {
                added_lines: 1,
                removed_lines: 0,
                modified_lines: 2,
            }
        );
        assert_eq!(comparison.word_count_delta(), 2);
        assert_eq!(
            comparison.lines[0].kind,
            HistoryComparisonLineKind::Modified
        );
        assert_eq!(
            comparison.lines[0]
                .before
                .as_ref()
                .map(|line| line.line_number),
            Some(1)
        );
        assert_eq!(
            comparison.lines[0]
                .after
                .as_ref()
                .map(|line| line.line_number),
            Some(1)
        );
        assert_eq!(
            comparison.lines[0]
                .before
                .as_ref()
                .expect("modified before line")
                .spans,
            [
                HistoryComparisonSpan {
                    kind: HistoryComparisonSpanKind::Unchanged,
                    text: "The ".to_owned(),
                },
                HistoryComparisonSpan {
                    kind: HistoryComparisonSpanKind::Removed,
                    text: "blue".to_owned(),
                },
                HistoryComparisonSpan {
                    kind: HistoryComparisonSpanKind::Unchanged,
                    text: " house".to_owned(),
                },
            ]
        );
        assert_eq!(
            comparison.lines[1].kind,
            HistoryComparisonLineKind::Unchanged
        );
        assert_eq!(
            comparison.lines[2].kind,
            HistoryComparisonLineKind::Modified
        );
        assert_eq!(comparison.lines[3].kind, HistoryComparisonLineKind::Added);
        assert!(comparison.lines[3].before.is_none());
        assert_eq!(
            comparison.lines[3]
                .after
                .as_ref()
                .map(|line| line.line_number),
            Some(4)
        );
    }

    #[test]
    fn history_comparison_refuses_unrelated_loaded_documents() {
        let history = HistoryState {
            preview: Some(HistoryPreviewData {
                checkpoint: history_row(
                    "checkpoint-7",
                    HistoryCheckpointCategory::Autosave,
                    None,
                    vec!["chapter-one"],
                ),
                resource_paths: Vec::new(),
                project_changes: None,
                document: Some(HistoryDocumentPreview {
                    document_id: "chapter-one".to_owned(),
                    canonical_path: "documents/chapter-one.html".to_owned(),
                    semantic: SemanticDocument::default(),
                }),
            }),
            current_document: Some(HistoryCurrentDocument {
                document_id: "chapter-two".to_owned(),
                title: "Chapter Two".to_owned(),
                body: String::new(),
                semantic: SemanticDocument::default(),
            }),
            ..HistoryState::default()
        };

        assert_eq!(history.comparison(), None);
    }

    #[test]
    fn history_preview_reducer_accepts_prebuilt_comparison_without_recomputing_it() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        let checkpoint = history_row(
            "checkpoint-7",
            HistoryCheckpointCategory::Autosave,
            None,
            vec!["chapter-one"],
        );
        let preview = HistoryPreviewData {
            checkpoint: checkpoint.clone(),
            resource_paths: vec!["documents/chapter-one.html".to_owned()],
            project_changes: None,
            document: Some(HistoryDocumentPreview {
                document_id: "chapter-one".to_owned(),
                canonical_path: "documents/chapter-one.html".to_owned(),
                semantic: SemanticDocument::default(),
            }),
        };
        let comparison = HistoryComparison {
            path: Vec::new(),
            checkpoint_id: checkpoint.checkpoint_id.clone(),
            document_id: "chapter-one".to_owned(),
            document_title: "Chapter One".to_owned(),
            lines: Vec::new(),
        };
        let ticket = workspace.begin_task(ProjectTask::PreviewHistory {
            checkpoint_id: checkpoint.checkpoint_id,
        });

        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::HistoryPreviewReady {
                    preview: Box::new(preview.clone()),
                    current_document: Some(HistoryCurrentDocument {
                        document_id: "chapter-one".to_owned(),
                        title: "Chapter One".to_owned(),
                        body: String::new(),
                        semantic: SemanticDocument::default(),
                    }),
                    comparison: Some(comparison.clone()),
                },
            ))
        );
        assert_eq!(workspace.history().preview(), Some(&preview));
        assert_eq!(workspace.history().comparison(), Some(&comparison));

        workspace.set_history_current_document(None);
        assert_eq!(workspace.history().comparison(), None);
    }

    #[test]
    fn settings_navigation_exposes_both_dictionary_scopes() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::SettingsAppearance);
        assert_eq!(
            workspace
                .settings()
                .categories()
                .map(|category| category.label),
            [
                "Appearance",
                "AI assistant",
                "Keyboard shortcuts",
                "Dictionaries"
            ]
        );

        workspace.update(ProjectMessage::SelectSettingsCategory(
            SettingsCategory::Dictionaries,
        ));
        assert_eq!(
            workspace.settings().selected_category(),
            SettingsCategory::Dictionaries
        );

        let dictionaries = workspace.settings().dictionaries();
        assert_eq!(dictionaries.language(), "en-US");
        assert_eq!(dictionaries.selected_scope(), DictionaryScope::Project);
        assert_eq!(
            dictionaries
                .scopes()
                .map(|scope| (scope.scope, scope.available, scope.selected)),
            [
                (DictionaryScope::Project, true, true),
                (DictionaryScope::Global, true, false),
            ]
        );

        workspace.update(ProjectMessage::SelectDictionaryScope(
            DictionaryScope::Global,
        ));
        assert_eq!(
            workspace.settings().dictionaries().selected_scope(),
            DictionaryScope::Global
        );
    }

    #[test]
    fn dictionary_settings_keeps_project_words_separate_from_global_words() {
        let project_id = parchmint_domain::ProjectId::from_bytes([0x47; 16]);
        let mut project = Project::new(project_id);
        project.dictionary.insert("harbor").unwrap();
        let workspace = ProjectWorkspace::from_snapshot(&ProjectSnapshot {
            project,
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        });

        assert_eq!(
            workspace.settings().dictionaries().words(),
            Some(["harbor".to_owned()].as_slice())
        );
        assert!(workspace.settings().dictionaries().global_words.is_none());
    }

    #[test]
    fn submitting_an_empty_dictionary_field_matches_the_disabled_add_button() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        for value in ["", "   "] {
            workspace.update(ProjectMessage::EditDictionaryWord(value.into()));
            assert!(
                workspace
                    .update(ProjectMessage::AddDictionaryWord)
                    .is_empty()
            );
            assert!(workspace.modal().is_none());
            assert_eq!(workspace.settings.dictionaries.word_draft(), value);
        }
    }

    #[test]
    fn dictionary_refreshes_do_not_clear_unsubmitted_or_newer_drafts() {
        let mut project = Project::new(parchmint_domain::ProjectId::from_bytes([0x75; 16]));
        project.dictionary.insert("harbor").unwrap();
        let snapshot = ProjectSnapshot {
            project,
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = ProjectWorkspace::from_snapshot(&snapshot);
        workspace.update(ProjectMessage::EditDictionaryWord("harbor".into()));
        workspace.reconcile_snapshot(&snapshot);
        assert_eq!(workspace.settings.dictionaries.word_draft(), "harbor");
        workspace.set_global_dictionary_words(vec!["harbor".into()]);
        assert_eq!(workspace.settings.dictionaries.word_draft(), "harbor");

        workspace.update(ProjectMessage::EditDictionaryWord("lantern".into()));
        workspace.update(ProjectMessage::AddDictionaryWord);
        workspace.update(ProjectMessage::EditDictionaryWord("harbor".into()));
        workspace.reconcile_snapshot(&snapshot);
        assert_eq!(workspace.settings.dictionaries.word_draft(), "harbor");
    }

    #[test]
    fn dictionary_confirmation_belongs_to_the_submitted_scope() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::EditDictionaryWord("harbor".into()));
        workspace.update(ProjectMessage::AddDictionaryWord);
        workspace.update(ProjectMessage::SelectDictionaryScope(
            DictionaryScope::Global,
        ));
        workspace.set_global_dictionary_words(vec!["harbor".into()]);
        assert_eq!(workspace.settings.dictionaries.word_draft(), "harbor");
    }

    #[test]
    fn dictionary_confirmation_clears_only_the_unchanged_submitted_draft() {
        let mut snapshot = ProjectSnapshot {
            project: Project::new(parchmint_domain::ProjectId::from_bytes([0x76; 16])),
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = ProjectWorkspace::from_snapshot(&snapshot);
        workspace.update(ProjectMessage::EditDictionaryWord(" harbor ".into()));
        workspace.update(ProjectMessage::AddDictionaryWord);
        workspace.reconcile_snapshot(&snapshot);
        assert_eq!(workspace.settings.dictionaries.word_draft(), " harbor ");
        snapshot.project.dictionary.insert("harbor").unwrap();
        workspace.reconcile_snapshot(&snapshot);
        assert!(workspace.settings.dictionaries.word_draft().is_empty());

        workspace.update(ProjectMessage::EditDictionaryWord("lantern".into()));
        workspace.update(ProjectMessage::AddDictionaryWord);
        workspace.update(ProjectMessage::EditDictionaryWord("lanterns".into()));
        workspace.update(ProjectMessage::EditDictionaryWord("lantern".into()));
        snapshot.project.dictionary.insert("lantern").unwrap();
        workspace.reconcile_snapshot(&snapshot);
        assert_eq!(workspace.settings.dictionaries.word_draft(), "lantern");
    }

    #[test]
    fn dictionary_edits_keep_scopes_and_unsaved_drafts_separate() {
        let project = Project::new(parchmint_domain::ProjectId::from_bytes([0x74; 16]));
        let snapshot = ProjectSnapshot {
            project,
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = ProjectWorkspace::from_snapshot(&snapshot);
        workspace.update(ProjectMessage::EditDictionaryWord("two words".into()));
        assert!(
            workspace
                .update(ProjectMessage::AddDictionaryWord)
                .is_empty()
        );
        assert!(workspace.modal().is_some());
        assert_eq!(workspace.settings.dictionaries.word_draft(), "two words");
        workspace.update(ProjectMessage::DismissModal);
        workspace.update(ProjectMessage::EditDictionaryWord("harbor".into()));
        assert_eq!(
            workspace.update(ProjectMessage::AddDictionaryWord),
            vec![ProjectEffect::UpdateDictionaryWord {
                word: "harbor".into(),
                add: true
            }]
        );
        workspace.reconcile_snapshot(&snapshot);
        assert_eq!(
            workspace.settings.dictionaries.word_draft(),
            "harbor",
            "a failed save must retain the draft"
        );
        workspace.update(ProjectMessage::SelectDictionaryScope(
            DictionaryScope::Global,
        ));
        assert!(
            workspace
                .update(ProjectMessage::AddDictionaryWord)
                .is_empty(),
            "wait for the global dictionary to load"
        );
        workspace.set_global_dictionary_words(vec!["lantern".into()]);
        assert_eq!(
            workspace.update(ProjectMessage::AddDictionaryWord),
            vec![ProjectEffect::UpdateGlobalDictionaryWord {
                word: "harbor".into(),
                add: true
            }]
        );
        workspace.set_global_dictionary_words(vec!["harbor".into(), "lantern".into()]);
        assert!(workspace.settings.dictionaries.word_draft().is_empty());
        workspace.reconcile_snapshot(&snapshot);
        assert_eq!(
            workspace.settings.dictionaries.selected_scope(),
            DictionaryScope::Global
        );
        assert_eq!(
            workspace.settings.dictionaries.words().unwrap(),
            ["harbor", "lantern"]
        );
        assert_eq!(
            workspace.update(ProjectMessage::RemoveDictionaryWord("harbor".into())),
            vec![ProjectEffect::UpdateGlobalDictionaryWord {
                word: "harbor".into(),
                add: false
            }]
        );
        workspace.update(ProjectMessage::SelectDictionaryScope(
            DictionaryScope::Project,
        ));
        assert!(workspace.settings.dictionaries.words().unwrap().is_empty());
    }

    #[test]
    fn recovery_summary_resolves_titles_without_inventing_missing_display_data() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::ErrorRecovery);
        let ticket = workspace.begin_task(ProjectTask::ReconcileRecovery);
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::RecoveryAvailable {
                    accepted_records: 2,
                    affected_documents: vec![("chapter-one".to_owned(), 8)],
                    isolation: None,
                },
            ))
        );

        assert_eq!(workspace.recovery().accepted_records(), 2);
        assert_eq!(
            workspace.recovery_summary(),
            [RecoveryDocumentSummary {
                document_id: "chapter-one",
                display_title: Some("Chapter One"),
                recovered_word_count: None,
                last_edit: None,
                revision: 8,
            }]
        );
        assert_eq!(
            workspace.recovery().history_preservation(),
            RecoveryHistoryPreservation::Unavailable
        );
    }

    #[test]
    fn named_snapshot_trims_name_and_exposes_success_or_error_state() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        assert!(
            workspace
                .update(ProjectMessage::RequestNamedSnapshot("   ".to_owned()))
                .is_empty()
        );
        assert_eq!(
            workspace.history().error(),
            Some("A milestone name is required.")
        );

        let effects = workspace.update(ProjectMessage::RequestNamedSnapshot(
            " Before launch ".to_owned(),
        ));
        assert_eq!(
            effects,
            [ProjectEffect::CreateNamedSnapshot(
                "Before launch".to_owned()
            )]
        );
        assert!(workspace.history().is_creating_named_snapshot());
        assert!(
            workspace
                .update(ProjectMessage::RequestNamedSnapshot("Duplicate".into()))
                .is_empty()
        );
        workspace.update(ProjectMessage::SetNamedSnapshotDraft("New draft".into()));
        assert_eq!(workspace.history().named_snapshot_draft(), "Before launch");
        workspace.complete_history_workflow();
        assert!(!workspace.history().is_creating_named_snapshot());
        assert_eq!(workspace.history().named_snapshot_draft(), "");

        workspace.fail_history_workflow("duplicate snapshot name".to_owned());
        assert_eq!(workspace.history().error(), Some("duplicate snapshot name"));
    }

    #[test]
    fn history_document_scope_is_named_and_independent_of_editor_focus() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        assert_eq!(workspace.history_scope_label(), "Project history");
        workspace.update(ProjectMessage::SetHistoryDocumentFilter(Some(
            "chapter-one".to_owned(),
        )));
        let label = workspace.history_scope_label();
        assert!(label.contains("Chapter One"));
        assert!(label.contains("Manuscript"));
        workspace.editor_mut().update(EditorMessage::OpenTab {
            pane: EditorPane::Companion,
            tab: TabSpec::new("research-notes", "Research Notes"),
        });
        assert_eq!(workspace.history_scope_label(), label);
        assert_eq!(
            workspace.history().active_document_filter(),
            Some("chapter-one")
        );
    }

    #[test]
    fn document_history_restore_requires_preview_and_captures_its_explicit_target() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        let checkpoint = workspace.history.checkpoints[0].clone();
        workspace.update(ProjectMessage::SetHistoryDocumentFilter(Some(
            "chapter-one".to_owned(),
        )));
        workspace.history.checkpoints = vec![checkpoint.clone()];
        let request = ProjectMessage::RequestHistoryRestore {
            checkpoint_id: checkpoint.checkpoint_id.clone(),
        };
        workspace.update(request.clone());
        assert!(
            workspace.modal().is_none(),
            "no document preview, no restore"
        );
        workspace.history.preview = Some(HistoryPreviewData {
            checkpoint: checkpoint.clone(),
            resource_paths: Vec::new(),
            project_changes: None,
            document: Some(HistoryDocumentPreview {
                document_id: "chapter-one".to_owned(),
                canonical_path: "chapter.html".to_owned(),
                semantic: SemanticDocument::default(),
            }),
        });
        workspace.update(request);
        assert!(
            matches!(workspace.modal(), Some(ProjectModal::HistoryRestore {
            scope: HistoryRestoreScope::Document { ref document_id }, ..
        }) if document_id == "chapter-one")
        );
        workspace.update(ProjectMessage::SetHistoryDocumentFilter(None));
        assert_eq!(
            workspace.update(ProjectMessage::ConfirmHistoryRestore),
            vec![ProjectEffect::RestoreHistory {
                checkpoint_id: checkpoint.checkpoint_id,
                scope: HistoryRestoreScope::Document {
                    document_id: "chapter-one".to_owned()
                },
            }]
        );
        let busy = workspace.modal();
        assert!(matches!(busy, Some(ProjectModal::HistoryRestoring { .. })));
        assert!(
            workspace
                .update(ProjectMessage::ConfirmHistoryRestore)
                .is_empty()
        );
        workspace.update(ProjectMessage::DismissModal);
        assert_eq!(workspace.modal(), busy);
        workspace.complete_history_workflow();
        assert!(workspace.modal().is_none());
        workspace.modal = busy;
        workspace.fail_history_workflow("Checkpoint could not be saved".to_owned());
        assert!(matches!(
            workspace.modal(),
            Some(ProjectModal::Error { .. })
        ));
    }

    #[test]
    fn reopening_the_same_history_scope_preserves_selection_and_pending_work() {
        for scope in [None, Some("chapter-one".to_owned())] {
            let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
            workspace.update(ProjectMessage::SetHistoryDocumentFilter(scope.clone()));
            workspace.history.checkpoints = vec![history_row(
                "selected",
                HistoryCheckpointCategory::NamedSnapshot,
                Some("Before revision"),
                vec!["chapter-one"],
            )];
            workspace.update(ProjectMessage::SelectHistoryCheckpoint("selected".into()));
            workspace.update(ProjectMessage::SetHistoryScroll(120.0));
            let ticket = workspace.begin_task(ProjectTask::PreviewHistory {
                checkpoint_id: "selected".into(),
            });

            workspace.update(ProjectMessage::SetHistoryDocumentFilter(scope));

            assert_eq!(
                workspace.history.selected_checkpoint_id.as_deref(),
                Some("selected")
            );
            assert_eq!(workspace.history.checkpoints.len(), 1);
            assert_eq!(workspace.history.scroll_offset, 120.0);
            assert!(
                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                    ticket,
                    ProjectTaskPayload::Failed("Comparison unavailable".into()),
                ))
            );
        }
    }

    #[test]
    fn changing_history_filter_rejects_pending_results_and_errors() {
        for fail in [false, true] {
            let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
            let list = workspace.begin_task(ProjectTask::LoadHistory);
            let preview = workspace.begin_task(ProjectTask::PreviewHistory {
                checkpoint_id: "autosave-17".to_owned(),
            });
            workspace.update(ProjectMessage::SetHistoryDocumentFilter(Some(
                "chapter-two".to_owned(),
            )));
            let checkpoint = history_row(
                "autosave-17",
                HistoryCheckpointCategory::Autosave,
                None,
                vec!["chapter-one"],
            );
            let list_payload = if fail {
                ProjectTaskPayload::Failed("Old list failed".to_owned())
            } else {
                ProjectTaskPayload::HistoryLoaded {
                    checkpoints: vec![checkpoint.clone()],
                }
            };
            let preview_payload = if fail {
                ProjectTaskPayload::Failed("Old preview failed".to_owned())
            } else {
                ProjectTaskPayload::HistoryPreviewReady {
                    preview: Box::new(HistoryPreviewData {
                        checkpoint,
                        resource_paths: Vec::new(),
                        project_changes: None,
                        document: None,
                    }),
                    current_document: None,
                    comparison: None,
                }
            };
            assert!(
                !workspace
                    .accept_completion(ProjectTaskCompletion::for_ticket(list, list_payload,))
            );
            assert!(
                !workspace
                    .accept_completion(
                        ProjectTaskCompletion::for_ticket(preview, preview_payload,)
                    )
            );
            assert!(workspace.history().preview().is_none());
            assert!(workspace.history().error().is_none());
            assert!(!workspace.has_pending_tasks());

            let refreshed = workspace.begin_task(ProjectTask::LoadHistory);
            assert!(
                workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                    refreshed,
                    ProjectTaskPayload::HistoryLoaded {
                        checkpoints: Vec::new(),
                    },
                ))
            );
        }
    }

    #[test]
    fn history_active_document_filter_and_preview_reject_stale_selection() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        workspace.finish_history_page(Some("old-page".to_owned()));
        workspace.update(ProjectMessage::SetHistoryDocumentFilter(Some(
            "chapter-one".to_owned(),
        )));
        assert_eq!(
            workspace.history().active_document_filter(),
            Some("chapter-one")
        );
        assert_eq!(workspace.history().visible_checkpoints().count(), 0);
        assert_eq!(workspace.history().next_cursor(), None);

        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        let first = workspace.begin_task(ProjectTask::PreviewHistory {
            checkpoint_id: "snapshot-draft-two".to_owned(),
        });
        let second = workspace.begin_task(ProjectTask::PreviewHistory {
            checkpoint_id: "autosave-17".to_owned(),
        });
        let first_preview = HistoryPreviewData {
            checkpoint: history_row(
                "snapshot-draft-two",
                HistoryCheckpointCategory::NamedSnapshot,
                Some("Draft Two"),
                vec!["chapter-one"],
            ),
            resource_paths: vec!["documents/chapter-one.json".to_owned()],
            project_changes: None,
            document: None,
        };
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                first,
                ProjectTaskPayload::HistoryPreviewReady {
                    preview: Box::new(first_preview),
                    current_document: None,
                    comparison: None,
                },
            ))
        );

        let preview = HistoryPreviewData {
            checkpoint: history_row(
                "autosave-17",
                HistoryCheckpointCategory::Autosave,
                None,
                vec!["chapter-one"],
            ),
            resource_paths: vec!["documents/chapter-one.json".to_owned()],
            project_changes: None,
            document: None,
        };
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                second,
                ProjectTaskPayload::HistoryPreviewReady {
                    preview: Box::new(preview.clone()),
                    current_document: None,
                    comparison: None,
                },
            ))
        );
        assert_eq!(workspace.history().preview(), Some(&preview));

        workspace.set_history_current_document(Some(HistoryCurrentDocument {
            document_id: "chapter-one".to_owned(),
            title: "Chapter One".to_owned(),
            body: "<p>Current text</p>".to_owned(),
            semantic: SemanticDocument::default(),
        }));
        assert_eq!(
            workspace
                .history()
                .current_document()
                .map(|document| document.body.as_str()),
            Some("<p>Current text</p>")
        );
    }

    #[test]
    fn reopened_deleted_tombstone_requests_and_accepts_only_its_checkpoint_content() {
        let node = parchmint_domain::NodeId::from_bytes([0x31; 16]);
        let document = parchmint_domain::DocumentId::from_bytes([0x32; 16]);
        let checkpoint = parchmint_domain::CheckpointId::from_bytes([0x33; 16]);
        let mut project = Project::new(parchmint_domain::ProjectId::from_bytes([0x34; 16]));
        project = parchmint_domain::apply_project_command(
            &project,
            project.revision,
            parchmint_domain::ProjectCommand::create_document(
                node,
                document,
                parchmint_domain::NodeId::manuscript_root(),
                0,
                "Deleted chapter",
            ),
        )
        .unwrap()
        .project;
        project = parchmint_domain::apply_project_command(
            &project,
            project.revision,
            parchmint_domain::ProjectCommand::delete_node_from_checkpoint(node, 99, checkpoint),
        )
        .unwrap()
        .project;
        let snapshot = ProjectSnapshot {
            project,
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = ProjectWorkspace::from_snapshot(&snapshot);
        let effect = workspace
            .selected_deleted_preview_effect()
            .expect("reopened tombstone should request History content");
        let ProjectEffect::PreviewDeleted {
            node_id,
            checkpoint_id,
            document_id,
        } = effect
        else {
            panic!("unexpected deleted preview effect")
        };
        let ticket = workspace.begin_task(ProjectTask::PreviewDeleted {
            node_id: node_id.clone(),
            checkpoint_id: checkpoint_id.clone(),
            document_id: document_id.clone(),
        });
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket.clone(),
                ProjectTaskPayload::DeletedPreviewReady {
                    node_id: node_id.clone(),
                    checkpoint_id: "stale".into(),
                    document_id: document_id.clone(),
                    semantic: SemanticDocument::default(),
                },
            ))
        );
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::DeletedPreviewReady {
                    node_id,
                    checkpoint_id,
                    document_id,
                    semantic: SemanticDocument::default(),
                },
            ))
        );
        assert!(workspace.recently_deleted().selected_preview().is_some());
        workspace.reconcile_snapshot(&snapshot);
        assert!(workspace.recently_deleted().selected_preview().is_some());
        assert!(workspace.selected_deleted_preview_effect().is_none());

        let mut changed = snapshot.clone();
        changed
            .project
            .deleted
            .get_mut(&node)
            .unwrap()
            .restoring_checkpoint = Some(parchmint_domain::CheckpointId::from_bytes([0x35; 16]));
        workspace.reconcile_snapshot(&changed);
        assert!(workspace.recently_deleted().selected_preview().is_none());
        assert!(workspace.selected_deleted_preview_effect().is_some());
    }

    #[test]
    fn stale_session_request_payload_and_revision_are_rejected() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        let first = workspace.begin_task(ProjectTask::ReplacementPreview);
        let second = workspace.begin_task(ProjectTask::ReplacementPreview);
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                first,
                ProjectTaskPayload::ReplacementPreviewReady,
            ))
        );
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                second.clone(),
                ProjectTaskPayload::HistoryPreviewReady {
                    preview: Box::new(HistoryPreviewData {
                        checkpoint: HistoryCheckpointRow {
                            checkpoint_id: "checkpoint".to_owned(),
                            sequence: 1,
                            category: HistoryCheckpointCategory::Autosave,
                            affected_document_ids: Vec::new(),
                            name: None,
                            recorded_at_unix_millis: None,
                        },
                        resource_paths: Vec::new(),
                        project_changes: None,
                        document: None,
                    }),
                    current_document: None,
                    comparison: None,
                },
            ))
        );

        workspace.update(ProjectMessage::MarkDirty(2));
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                second,
                ProjectTaskPayload::ReplacementPreviewReady,
            ))
        );

        let old_session = workspace.begin_task(ProjectTask::LoadHistory);
        workspace.begin_session(38, 2);
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                old_session,
                ProjectTaskPayload::HistoryLoaded {
                    checkpoints: Vec::new(),
                },
            ))
        );
    }

    #[test]
    fn streaming_search_keeps_only_its_exact_live_request() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        let ticket = workspace.begin_task(ProjectTask::GlobalSearch { generation: 0 });
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket.clone(),
                ProjectTaskPayload::SearchBatch {
                    results: Vec::new(),
                    finished: false,
                },
            ))
        );
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::SearchBatch {
                    results: Vec::new(),
                    finished: true,
                },
            ))
        );
    }

    #[test]
    fn a_new_query_invalidates_the_older_search_family_ticket() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        workspace.update(ProjectMessage::SetGlobalSearchQuery("river".to_owned()));
        let first = workspace.begin_task(ProjectTask::GlobalSearch { generation: 1 });
        workspace.update(ProjectMessage::SetGlobalSearchQuery("bridge".to_owned()));
        let second = workspace.begin_task(ProjectTask::GlobalSearch { generation: 2 });

        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                first,
                ProjectTaskPayload::SearchBatch {
                    results: Vec::new(),
                    finished: true,
                },
            ))
        );
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                second,
                ProjectTaskPayload::SearchBatch {
                    results: Vec::new(),
                    finished: true,
                },
            ))
        );
    }

    #[test]
    fn a_save_payload_cannot_claim_a_different_frontier_than_its_ticket() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let ticket = workspace.begin_task(ProjectTask::Save {
            through_revision: 1,
        });
        assert!(
            !workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::SavedThrough(2),
            ))
        );
    }

    #[test]
    fn drag_preview_moves_selected_subtrees_without_changing_the_outline() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.explorer.expanded.remove("research");
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "part-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Additive,
        });
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "part-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        let destination = DragDestination::IntoGroup("research".to_owned());
        assert!(
            workspace
                .update(ProjectMessage::PreviewHierarchyDrop {
                    surface: HierarchySurface::Cards,
                    destination: Some(destination.clone()),
                })
                .is_empty()
        );
        let preview = workspace.displayed_explorer();
        assert_eq!(
            preview.nodes["research"].children,
            ["research-notes", "part-one"]
        );
        assert_eq!(preview.nodes["manuscript"].children, ["chapter-three"]);
        assert_eq!(
            preview.nodes["part-one"].children,
            ["chapter-one", "chapter-two"]
        );
        assert_eq!(preview.nodes["chapter-one"].section_id, "research");
        assert!(preview.expanded.contains("research"));
        assert_eq!(
            workspace.explorer.nodes["part-one"].parent.as_deref(),
            Some("manuscript")
        );
        assert_eq!(
            workspace.explorer.nodes["chapter-one"].section_id,
            "manuscript"
        );
        assert!(!workspace.explorer.expanded.contains("research"));
        assert_eq!(
            workspace.preview_destination(
                "chapter-one",
                DragDestination::BeforeSibling("chapter-one".to_owned())
            ),
            Some(DragDestination::BeforeSibling("part-one".to_owned()))
        );
        workspace.update(ProjectMessage::LeaveHierarchySurface(
            HierarchySurface::Explorer,
        ));
        assert!(workspace.displayed_explorer().expanded.contains("research"));
        workspace.update(ProjectMessage::CancelHierarchyDrag);
        assert!(!workspace.displayed_explorer().expanded.contains("research"));
        assert!(
            workspace
                .update(ProjectMessage::CommitHierarchyDrag)
                .is_empty()
        );
    }

    #[test]
    fn card_drag_preserves_editing_geometry_and_cancel_restores_order() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let editing = |workspace: &ProjectWorkspace| {
            ["part-one", "chapter-one", "chapter-two", "chapter-three"]
                .into_iter()
                .filter_map(|id| workspace.cards().item_by_id(id))
                .map(|item| (item.node_id.to_owned(), item.row_height(320.0)))
                .collect::<BTreeMap<_, _>>()
        };
        let before = editing(&workspace);
        let order = workspace
            .explorer
            .preorder_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "chapter-two".to_owned(),
            grab_offset: Point::new(93.0, 31.0),
            width: 270.0,
        });
        assert_eq!(editing(&workspace), before);
        assert_eq!(
            workspace.card_drag_geometry(),
            (Point::new(93.0, 31.0), 270.0)
        );
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::BeforeSibling("chapter-one".to_owned())),
        });
        assert_eq!(editing(&workspace), before);
        assert_ne!(
            workspace.displayed_explorer().preorder_ids(),
            order.iter().map(String::as_str).collect::<Vec<_>>()
        );
        // An invalid hover leaves the card in flight, without reserving its
        // original slot or moving its neighbors again.
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: None,
        });
        assert!(
            !workspace
                .displayed_explorer()
                .preorder_ids()
                .contains(&"chapter-two")
        );
        workspace.update(ProjectMessage::CancelHierarchyDrag);
        assert_eq!(editing(&workspace), before);
        assert_eq!(
            workspace.displayed_explorer().preorder_ids(),
            order.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn beginning_a_card_drag_removes_its_source_slot() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "chapter-two".into(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        assert!(
            !workspace
                .displayed_explorer()
                .preorder_ids()
                .contains(&"chapter-two")
        );
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: None,
        });
        assert!(workspace.hierarchy_drag_destination().is_none());
        assert!(
            !workspace
                .displayed_explorer()
                .preorder_ids()
                .contains(&"chapter-two")
        );
        assert!(
            workspace
                .update(ProjectMessage::CommitHierarchyDrag)
                .is_empty()
        );
    }

    #[test]
    fn invalid_card_hover_returns_to_the_same_vacant_layout() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "chapter-two".into(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        let vacant = workspace.cards().grid_rows(3, 800.0).rows.clone();
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::BeforeSibling("chapter-one".into())),
        });
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: None,
        });
        assert_eq!(workspace.cards().grid_rows(3, 800.0).rows, vacant);
        assert!(
            !workspace
                .displayed_explorer()
                .preorder_ids()
                .contains(&"chapter-two")
        );
    }

    #[test]
    fn disclosure_after_a_drag_toggles_the_restored_state() {
        let _settled = crate::motion::SettledMotion::new();
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "part-one".into(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        assert!(!workspace.cards_expanded.contains("part-one"));
        assert!(workspace.pointer_drag.is_none());
    }

    #[test]
    fn losing_a_drop_target_restores_the_dragged_groups_disclosure() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "part-one".into(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::BeforeSibling("chapter-three".into())),
        });
        workspace.explorer.nodes.remove("chapter-three");
        workspace.reconcile_pointer_drag();
        assert!(workspace.pointer_drag.is_none());
        assert!(workspace.cards_expanded.contains("part-one"));
        assert!(workspace.cards_drag_destination.is_none());
    }

    #[test]
    fn dragging_a_group_collapses_it_and_cancel_restores_expansion() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        assert!(workspace.cards_expanded.contains("part-one"));
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "part-one".to_owned(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        // The subtree travels as one atomic card: children hide for the drag.
        assert!(!workspace.cards_expanded.contains("part-one"));
        assert!(
            !workspace
                .cards()
                .items()
                .iter()
                .any(|item| item.node_id == "chapter-one" && item.visible)
        );
        workspace.update(ProjectMessage::CancelHierarchyDrag);
        assert!(workspace.cards_expanded.contains("part-one"));
        assert!(
            workspace
                .cards()
                .items()
                .iter()
                .any(|item| item.node_id == "chapter-one" && item.visible)
        );
    }

    #[test]
    fn committing_a_group_drag_restores_expansion_and_keeps_children() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "part-one".to_owned(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        assert!(!workspace.cards_expanded.contains("part-one"));
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::IntoGroup("research".to_owned())),
        });
        workspace.update(ProjectMessage::CommitHierarchyDrag);
        assert!(workspace.cards_expanded.contains("part-one"));
        let retained = workspace.drop_preview.as_ref().expect("retained preview");
        assert!(retained.expanded.contains("part-one"));
        assert_eq!(
            retained.nodes["part-one"].children,
            ["chapter-one", "chapter-two"]
        );
    }

    #[test]
    fn card_drag_can_return_to_its_source_slot_in_one_gesture() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let selected_before = workspace.explorer.selected.clone();
        let original = workspace
            .explorer
            .preorder_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "chapter-two".to_owned(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::BeforeSibling("chapter-one".to_owned())),
        });
        assert_ne!(
            workspace.displayed_explorer().preorder_ids(),
            original.iter().map(String::as_str).collect::<Vec<_>>()
        );
        let restore = workspace.preview_destination(
            "chapter-two",
            DragDestination::AfterSibling("chapter-two".to_owned()),
        );
        assert_eq!(
            restore,
            Some(DragDestination::BeforeSibling("chapter-two".to_owned()))
        );
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: restore,
        });
        assert_eq!(
            workspace.displayed_explorer().preorder_ids(),
            original.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(
            workspace
                .update(ProjectMessage::CommitHierarchyDrag)
                .is_empty()
        );
        assert!(workspace.pointer_drag.is_none());
        assert_eq!(workspace.explorer.selected, selected_before);
        let _settled = crate::motion::SettledMotion::new();
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        assert!(!workspace.cards_expanded.contains("part-one"));
    }

    #[test]
    fn adjacent_drop_into_the_original_slot_does_not_retain_a_preview() {
        let _settled = crate::motion::SettledMotion::new();
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        let before = workspace
            .explorer
            .preorder_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        workspace.update(ProjectMessage::BeginCardDrag {
            source_id: "chapter-two".into(),
            grab_offset: Point::new(10.0, 10.0),
            width: 270.0,
        });
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::AfterSibling("chapter-one".into())),
        });
        assert_eq!(workspace.displayed_explorer().preorder_ids(), before);
        assert!(
            workspace
                .update(ProjectMessage::CommitHierarchyDrag)
                .is_empty()
        );
        assert!(workspace.drop_preview.is_none());
        assert!(workspace.pointer_drag.is_none());
        assert!(workspace.cards_drag_destination.is_none());
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        assert!(!workspace.cards_expanded.contains("part-one"));
        assert!(!workspace.cards().item_by_id("chapter-two").unwrap().visible);
    }

    #[test]
    fn dragging_back_into_the_original_parent_restores_the_preview_order() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        let original = workspace
            .explorer
            .preorder_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-two".into(),
            gesture: SelectionGesture::Replace,
        });
        for parent in ["research", "part-one"] {
            let destination =
                workspace.preview_destination(parent, DragDestination::IntoGroup(parent.into()));
            assert!(destination.is_some());
            workspace.update(ProjectMessage::PreviewHierarchyDrop {
                surface: HierarchySurface::Cards,
                destination,
            });
        }
        assert_eq!(workspace.displayed_explorer().preorder_ids(), original);
    }

    #[test]
    fn dropping_into_a_collapsed_group_keeps_the_preview_disclosure() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.cards_expanded.remove("research");
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::IntoGroup("research".to_owned())),
        });
        assert!(!workspace.cards_expanded.contains("research"));
        let effects = workspace.update(ProjectMessage::CommitHierarchyDrag);
        assert!(matches!(
            effects.as_slice(),
            [ProjectEffect::MoveHierarchy { .. }]
        ));
        assert!(workspace.cards_expanded.contains("research"));
    }

    #[test]
    fn committed_drag_keeps_its_preview_until_the_move_finishes() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::PreviewHierarchyDrop {
            surface: HierarchySurface::Cards,
            destination: Some(DragDestination::AfterSibling("chapter-two".to_owned())),
        });
        assert!(matches!(
            workspace
                .update(ProjectMessage::CommitHierarchyDrag)
                .as_slice(),
            [ProjectEffect::MoveHierarchy { .. }]
        ));
        assert_eq!(
            workspace.displayed_explorer().nodes["part-one"].children,
            ["chapter-two", "chapter-one"]
        );
        assert_eq!(
            workspace.explorer.nodes["part-one"].children,
            ["chapter-one", "chapter-two"]
        );
        workspace.report_error("Move", "Failed".to_owned());
        assert_eq!(
            workspace.displayed_explorer().nodes["part-one"].children,
            ["chapter-one", "chapter-two"]
        );
    }

    #[test]
    fn pointer_drag_commits_only_a_live_validated_source_and_target() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        assert_eq!(workspace.hierarchy_drag_source(), Some("chapter-one"));
        let destination = DragDestination::AfterSibling("chapter-two".to_owned());
        workspace.update(ProjectMessage::SetDragDestination(Some(
            destination.clone(),
        )));
        assert_eq!(workspace.hierarchy_drag_destination(), Some(&destination));
        assert!(matches!(
            workspace.update(ProjectMessage::CommitHierarchyDrag).as_slice(),
            [ProjectEffect::MoveHierarchy { destination: actual, .. }] if actual == &destination
        ));
        assert_eq!(workspace.hierarchy_drag_source(), None);

        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SetDragDestination(Some(
            DragDestination::AfterSibling("chapter-two".to_owned()),
        )));
        workspace.explorer.nodes.remove("chapter-one");
        assert!(
            workspace
                .update(ProjectMessage::CommitHierarchyDrag)
                .is_empty()
        );
        assert_eq!(workspace.hierarchy_drag_source(), None);
    }

    #[test]
    fn pointer_drag_preserves_an_existing_multi_selection() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-two".to_owned(),
            gesture: SelectionGesture::Additive,
        });
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SetDragDestination(Some(
            DragDestination::AfterSibling("chapter-three".to_owned()),
        )));
        assert!(matches!(
            workspace.update(ProjectMessage::CommitHierarchyDrag).as_slice(),
            [ProjectEffect::MoveHierarchy { node_ids, .. }]
                if node_ids == &vec!["chapter-one".to_owned(), "chapter-two".to_owned()]
        ));
    }

    #[test]
    fn export_requires_an_explicit_destination_before_starting() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Export);
        assert!(!workspace.export().can_start());
        assert!(workspace.export().can_configure());
        assert_eq!(
            workspace.update(ProjectMessage::BrowseExportDestination),
            vec![ProjectEffect::ChooseExportDestination]
        );
        workspace.update(ProjectMessage::SetExportDestination(Some(
            "/tmp/manuscript.html".to_owned(),
        )));
        assert!(workspace.export().can_start());
        assert!(matches!(
            workspace.update(ProjectMessage::StartExport).as_slice(),
            [ProjectEffect::ExportEntireManuscript { .. }]
        ));
        assert!(!workspace.export().can_configure());
        assert!(
            workspace.update(ProjectMessage::StartExport).is_empty(),
            "a running export must not start a second job"
        );
    }

    #[test]
    fn cancelling_export_destination_choice_preserves_completed_result() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Export);
        workspace.update(ProjectMessage::SetExportDestination(Some(
            "/tmp/novel.html".into(),
        )));
        let artifact = ExportArtifact {
            token: ExportArtifactToken::from_raw(42),
            display_name: "novel.html".into(),
        };
        workspace.update(ProjectMessage::ExportSucceeded(artifact.clone()));
        for _ in 0..2 {
            workspace.update(ProjectMessage::BrowseExportDestination);
            assert!(!workspace.export().can_open_result());
            workspace.update(ProjectMessage::SetExportDestination(None));
            assert_eq!(
                workspace.export().state(),
                ExportState::Succeeded {
                    artifact: artifact.clone()
                }
            );
            assert_eq!(workspace.export().destination(), Some("/tmp/novel.html"));
            assert_eq!(
                workspace.update(ProjectMessage::OpenExportResult),
                vec![ProjectEffect::OpenExportResult(artifact.token)]
            );
            assert_eq!(
                workspace.update(ProjectMessage::RevealExportResult),
                vec![ProjectEffect::RevealExportResult(artifact.token)]
            );
        }
        workspace.update(ProjectMessage::BrowseExportDestination);
        workspace.update(ProjectMessage::SetExportDestination(Some(
            "/tmp/new.html".into(),
        )));
        assert_eq!(workspace.export().state(), ExportState::Ready);
        assert!(!workspace.export().can_open_result());
        workspace.update(ProjectMessage::BrowseExportDestination);
        workspace.update(ProjectMessage::SetExportDestination(None));
        assert_eq!(workspace.export().state(), ExportState::Ready);
    }

    #[test]
    fn cancelling_export_destination_choice_preserves_failure_feedback() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Export);
        workspace.update(ProjectMessage::ExportFailed(
            "Destination is not writable".into(),
        ));
        let before = workspace.export().state();
        workspace.update(ProjectMessage::BrowseExportDestination);
        workspace.update(ProjectMessage::SetExportDestination(None));
        assert_eq!(workspace.export().state(), before);
        assert!(workspace.export().can_configure());
    }

    #[test]
    fn export_cancellation_preserves_destination_and_busy_controls_ignore_changes() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Export);
        workspace.update(ProjectMessage::SetExportDestination(Some(
            "/tmp/novel.html".into(),
        )));
        workspace.update(ProjectMessage::BrowseExportDestination);
        assert!(
            workspace
                .update(ProjectMessage::BrowseExportDestination)
                .is_empty()
        );
        workspace.update(ProjectMessage::SetExportDestination(None));
        assert_eq!(workspace.export().destination(), Some("/tmp/novel.html"));
        assert!(workspace.export().can_start());
        workspace.update(ProjectMessage::StartExport);
        for cancelling in [false, true] {
            if cancelling {
                workspace.update(ProjectMessage::CancelExport);
            }
            let before = workspace.export().state();
            for action in [
                ProjectMessage::BrowseExportDestination,
                ProjectMessage::SetExportDestination(Some("/tmp/other.html".into())),
                ProjectMessage::SetExportNumbering(true),
                ProjectMessage::SetExportTitleSetting(ProjectExportSetting::Disabled),
                ProjectMessage::SetExportPageBreak(true),
            ] {
                assert!(workspace.update(action).is_empty());
            }
            assert_eq!(workspace.export().state(), before);
            assert_eq!(workspace.export().destination(), Some("/tmp/novel.html"));
            assert!(!workspace.export().numbers_documents());
            assert_eq!(
                workspace.export().project_settings(),
                ProjectExportSettings::default()
            );
        }
    }

    #[test]
    fn history_reinitialize_requires_availability_and_confirmation() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        workspace.update(ProjectMessage::HistoryMaintenanceLoaded(
            HistoryMaintenanceStatus::Reinitializable {
                problem: "damaged store".to_owned(),
            },
        ));
        assert!(
            workspace
                .update(ProjectMessage::RequestHistoryReinitialize)
                .is_empty()
        );
        assert_eq!(workspace.modal(), Some(ProjectModal::ReinitializeHistory));
        assert_eq!(
            workspace.update(ProjectMessage::ConfirmHistoryReinitialize),
            vec![ProjectEffect::ReinitializeHistory]
        );
    }

    #[test]
    fn collapsing_search_documents_preserves_matches_and_window_geometry() {
        let _settled = crate::motion::SettledMotion::new();
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        workspace.global_search.begin_query();
        workspace.global_search.append_results(
            (0..200)
                .map(|i| GlobalSearchResult {
                    document_id: format!("document-{}", i % 2),
                    match_id: format!("m{i}"),
                    prefix: String::new(),
                    matching_text: "river".into(),
                    suffix: String::new(),
                    indexed_revision: 1,
                })
                .collect(),
        );
        workspace.update(ProjectMessage::ToggleSearchDocument("document-0".into()));
        let search = workspace.global_search();
        assert_eq!(search.results().len(), 200);
        assert_eq!(search.document_count(), 2);
        assert_eq!(search.row_count(), 102);
        assert!(
            search
                .windowed_results()
                .all(|item| item.document_id == "document-1")
        );
        workspace.update(ProjectMessage::ToggleSearchDocument("document-1".into()));
        assert_eq!(workspace.global_search().windowed_rows().count(), 2);
        assert_eq!(workspace.global_search().windowed_results().count(), 0);
        workspace.update(ProjectMessage::ToggleSearchDocument("document-0".into()));
        assert_eq!(workspace.global_search().row_count(), 102);
    }

    #[test]
    fn search_disclosure_preserves_scroll_and_scales_virtualized_space() {
        crate::motion::set_reduced(false);
        let start = std::time::Instant::now();
        let _clock = crate::motion::FixedTime::new(start);
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        workspace.global_search.begin_query();
        workspace.global_search.append_results(
            (0..200)
                .map(|i| GlobalSearchResult {
                    document_id: "document".into(),
                    match_id: format!("m{i}"),
                    prefix: String::new(),
                    matching_text: "river".into(),
                    suffix: String::new(),
                    indexed_revision: 1,
                })
                .collect(),
        );
        workspace.global_search.scroll_offset = 22.0;
        workspace.update(ProjectMessage::ToggleSearchDocument("document".into()));
        assert_eq!(workspace.global_search.scroll_offset, 22.0);
        assert_eq!(
            workspace.global_search.row_count(),
            201,
            "closing rows stay mounted"
        );
        let _later = crate::motion::FixedTime::new(start + crate::motion::LAYOUT / 2);
        let search = workspace.global_search();
        let full = SEARCH_ROW_HEIGHT * 201.0;
        let visible = search.height_before_rows(usize::MAX);
        assert!(visible > SEARCH_ROW_HEIGHT && visible < full);
        let tail = search.padding_segments(80, usize::MAX);
        assert_eq!(
            tail.len(),
            1,
            "offscreen matches remain one animated spacer"
        );
        assert!(tail[0].1.is_some());
        workspace.update(ProjectMessage::ToggleSearchDocument("document".into()));
        assert_eq!(
            workspace.global_search.height_before_rows(usize::MAX),
            visible,
            "reversal stays continuous"
        );
    }

    #[test]
    fn opening_group_reserves_its_compact_extent_until_children_fill_it() {
        crate::motion::set_reduced(false);
        let start = std::time::Instant::now();
        let _clock = crate::motion::FixedTime::new(start);
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        {
            let _settled = crate::motion::SettledMotion::new();
            workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        }
        let cards = workspace.cards();
        let compact = cards.item("part-one").unwrap();
        let initial = compact.row_height(compact.grid_width(800.0, 3));
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        let mut previous = initial;
        for millis in (0..=416).step_by(16) {
            let _frame =
                crate::motion::FixedTime::new(start + std::time::Duration::from_millis(millis));
            let cards = workspace.cards();
            let rows = cards.grid_rows(3, 800.0);
            let first = rows
                .iter()
                .position(|row| row.start < row.end && rows.ids[row.start] == "part-one")
                .unwrap();
            let last = rows
                .iter()
                .position(|row| row.add_to.as_deref() == Some("part-one"))
                .unwrap();
            let extent = rows.offsets[last + 1] - rows.offsets[first];
            assert!(
                extent >= previous - 0.01,
                "following sibling moved up at {millis}ms: {previous} -> {extent}"
            );
            previous = extent;
        }
        let _finished =
            crate::motion::FixedTime::new(start + std::time::Duration::from_millis(416));
        workspace.update(ProjectMessage::FinishCardsGroupDisclosure(
            "part-one".into(),
        ));
        let cards = workspace.cards();
        let rows = cards.grid_rows(3, 800.0);
        let last = rows
            .iter()
            .position(|row| row.add_to.as_deref() == Some("part-one"))
            .unwrap();
        assert!(
            rows[last].tail_reserve == 0.0,
            "completion adds no residual space"
        );
    }

    #[test]
    fn group_disclosure_retains_closing_rows_and_reverses_without_a_jump() {
        let start = std::time::Instant::now();
        let _clock = crate::motion::FixedTime::new(start);
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        assert!(!workspace.cards_expanded.contains("part-one"));
        assert!(workspace.cards().group_mounted("part-one"));
        let before = workspace
            .cards()
            .grid_rows(3, 800.0)
            .offsets
            .last()
            .copied()
            .unwrap();
        let _clock = crate::motion::FixedTime::new(start + std::time::Duration::from_millis(80));
        let during = workspace
            .cards()
            .grid_rows(3, 800.0)
            .offsets
            .last()
            .copied()
            .unwrap();
        assert!(during < before);
        let fraction = workspace.cards_disclosures["part-one"].visible_fraction();
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        assert!(
            (workspace.cards_disclosures["part-one"].visible_fraction() - fraction).abs() < 0.01
        );
        assert!(workspace.cards().group_mounted("part-one"));
        let _clock = crate::motion::FixedTime::new(start + std::time::Duration::from_millis(320));
        workspace.update(ProjectMessage::FinishCardsGroupDisclosure(
            "part-one".into(),
        ));
        assert!(workspace.cards_expanded.contains("part-one"));
        assert!(workspace.cards_disclosures.is_empty());
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        let _clock = crate::motion::FixedTime::new(start + std::time::Duration::from_millis(600));
        workspace.update(ProjectMessage::FinishCardsGroupDisclosure(
            "part-one".into(),
        ));
        assert!(!workspace.cards_expanded.contains("part-one"));
    }

    #[test]
    fn collapsed_groups_hide_extra_details_and_children() {
        let _settled = crate::motion::SettledMotion::new();
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        let items = workspace.cards().items();
        let group = items
            .iter()
            .find(|item| item.node_id == "part-one")
            .unwrap();
        assert!(!group.expanded);
        assert!(!group.details_expanded);
        assert!(
            items
                .iter()
                .filter(|item| item.node_id == "chapter-one")
                .all(|item| !item.visible)
        );
    }

    #[test]
    fn last_subgroup_releases_packed_rows_before_disclosure_unmounts() {
        crate::motion::set_reduced(false);
        for (columns, width) in [(1, 360.0), (2, 700.0), (3, 1100.0)] {
            let start = std::time::Instant::now();
            let _clock = crate::motion::FixedTime::new(start);
            let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
            let mut parent = HierarchyNode::new(
                "parent",
                "Parent",
                "manuscript",
                Some("manuscript"),
                HierarchyNodeKind::Group,
            );
            parent.children = vec!["chapter-three".into(), "part-one".into()];
            workspace.explorer.nodes.insert("parent".into(), parent);
            workspace
                .explorer
                .nodes
                .get_mut("manuscript")
                .unwrap()
                .children = vec!["parent".into()];
            for id in ["part-one", "chapter-three"] {
                workspace.explorer.nodes.get_mut(id).unwrap().parent = Some("parent".into());
            }
            workspace.cards_expanded.insert("parent".into());
            workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
            if columns == 3 {
                let (anchor, offset) = workspace
                    .cards()
                    .closing_packing_anchor(columns, width, "add:parent")
                    .unwrap();
                assert_eq!(anchor, "chapter-three");
                assert!(offset.x > 0.0);
                assert_eq!(offset.y, 0.0);
            }
            let extent = || {
                workspace
                    .cards()
                    .grid_rows(columns, width)
                    .offsets
                    .last()
                    .copied()
                    .unwrap()
            };
            let mut previous = extent();
            for millis in (0..=200).step_by(8) {
                let _frame =
                    crate::motion::FixedTime::new(start + std::time::Duration::from_millis(millis));
                let current = extent();
                let cards = workspace.cards();
                let rows = cards.grid_rows(columns, width);
                for row in rows.iter().filter(|row| row.start == row.end) {
                    let key = format!("add:{}", row.add_to.as_deref().unwrap());
                    assert_eq!(cards.live_row_height(columns, width, &key), row.height);
                }
                assert!(
                    current <= previous + 0.01,
                    "collapse reversed at {millis}ms ({columns} columns): {previous} -> {current}"
                );
                previous = current;
            }
            let _frame =
                crate::motion::FixedTime::new(start + std::time::Duration::from_millis(200));
            workspace.update(ProjectMessage::FinishCardsGroupDisclosure(
                "part-one".into(),
            ));
            let settled = workspace
                .cards()
                .grid_rows(columns, width)
                .offsets
                .last()
                .copied()
                .unwrap();
            assert!(
                (previous - settled).abs() < 0.01,
                "unmount changed extent ({columns} columns): {previous} -> {settled}"
            );
            let opening = start + std::time::Duration::from_millis(220);
            let _frame = crate::motion::FixedTime::new(opening);
            workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
            let initial = workspace
                .cards()
                .grid_rows(columns, width)
                .offsets
                .last()
                .copied()
                .unwrap();
            assert!(
                (initial - settled).abs() < 0.01,
                "opening jumped ({columns} columns): {settled} -> {initial}"
            );
            previous = initial;
            for millis in (0..=200).step_by(8) {
                let _frame = crate::motion::FixedTime::new(
                    opening + std::time::Duration::from_millis(millis),
                );
                let current = workspace
                    .cards()
                    .grid_rows(columns, width)
                    .offsets
                    .last()
                    .copied()
                    .unwrap();
                assert!(
                    current >= previous - 0.01,
                    "opening reversed at {millis}ms ({columns} columns): {previous} -> {current}"
                );
                previous = current;
            }
            let _frame =
                crate::motion::FixedTime::new(opening + std::time::Duration::from_millis(200));
            workspace.update(ProjectMessage::FinishCardsGroupDisclosure(
                "part-one".into(),
            ));
            let settled = workspace
                .cards()
                .grid_rows(columns, width)
                .offsets
                .last()
                .copied()
                .unwrap();
            assert!(
                (previous - settled).abs() < 0.01,
                "opening completion changed extent ({columns} columns): {previous} -> {settled}"
            );
        }
    }

    #[test]
    fn closing_group_only_prepositions_cards_joining_its_compact_row() {
        let _clock = crate::motion::FixedTime::new(std::time::Instant::now());
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::ToggleCardsExpanded("part-one".into()));
        let offsets = workspace.cards().closing_packing_offsets(3, 800.0);
        assert!(offsets["chapter-three"].x > 0.0);
        assert!(offsets["chapter-three"].y < 0.0);
        assert_eq!(offsets["add:manuscript"], offsets["chapter-three"]);
        assert!(!offsets.contains_key("chapter-one"));
        assert!(!offsets.contains_key("part-one"));
    }

    #[test]
    fn search_rows_preserve_all_matches_and_global_counts_across_windows() {
        let mut search = GlobalSearchState::default();
        let results: Vec<_> = (0..200)
            .map(|index| GlobalSearchResult {
                document_id: format!("document-{}", index % 2),
                match_id: format!("match-{index}"),
                prefix: String::new(),
                matching_text: "river".to_owned(),
                suffix: String::new(),
                indexed_revision: 1,
            })
            .collect();
        for batch in results.chunks(64) {
            search.append_results(batch.to_vec());
        }
        assert_eq!(search.document_count(), 2);
        let mut seen = BTreeSet::new();
        let mut headings = 0;
        for start in [0, 80, 160, 201] {
            search.scroll_offset = start as f32 * SEARCH_ROW_HEIGHT;
            assert_eq!(search.result_window_start(), start);
            assert_eq!(search.windowed_rows().count(), (202 - start).min(80));
            let total_height = start as f32 * SEARCH_ROW_HEIGHT
                + search.windowed_rows().count() as f32 * SEARCH_ROW_HEIGHT
                + search.result_window_bottom_padding();
            assert_eq!(total_height, 202.0 * SEARCH_ROW_HEIGHT);
            assert_eq!(search.document_count(), 2);
            if start != 201 {
                for row in search.windowed_rows() {
                    match row {
                        GlobalSearchRow::Document { matches, .. } => {
                            assert_eq!(matches, 100);
                            headings += 1;
                        }
                        GlobalSearchRow::Match(index) => assert!(seen.insert(index)),
                    }
                }
            }
        }
        assert_eq!(headings, 2);
        assert_eq!(seen, (0..200).collect());
    }

    #[test]
    fn search_query_retains_one_noninteractive_outgoing_snapshot() {
        crate::motion::set_reduced(false);
        let _clock = crate::motion::FixedTime::new(std::time::Instant::now());
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        assert!(!workspace.global_search.results.is_empty());
        let old_count = workspace.global_search.results.len();
        workspace.global_search.begin_query();
        assert!(workspace.global_search.results.is_empty());
        let (old, exit) = workspace.global_search.outgoing().unwrap();
        assert_eq!(old.results.len(), old_count);
        assert!(old.outgoing.is_none());
        assert!(exit.active());
        workspace.global_search.begin_query();
        let (old, _) = workspace.global_search.outgoing().unwrap();
        assert_eq!(old.results.len(), old_count);
        assert!(old.outgoing.is_none());
    }

    #[test]
    fn search_and_history_windows_follow_scroll_offsets_without_folding_all_rows() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);
        workspace.global_search.begin_query();
        workspace.global_search.append_results(
            (0..200)
                .map(|index| GlobalSearchResult {
                    document_id: "chapter-one".to_owned(),
                    match_id: format!("match-{index}"),
                    prefix: String::new(),
                    matching_text: "x".to_owned(),
                    suffix: String::new(),
                    indexed_revision: 1,
                })
                .collect(),
        );
        workspace.update(ProjectMessage::SetGlobalSearchScroll(4_400.0));
        assert_eq!(workspace.global_search().result_window_start(), 100);
        assert_eq!(workspace.global_search().windowed_results().count(), 80);

        workspace.history.checkpoints = (0..200)
            .map(|index| HistoryCheckpointRow {
                checkpoint_id: format!("checkpoint-{index}"),
                sequence: index,
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: None,
            })
            .collect();
        workspace.update(ProjectMessage::SetHistoryScroll(7_320.0));
        assert_eq!(workspace.history().checkpoint_window().start, 100);
        assert_eq!(workspace.history().windowed_checkpoints().count(), 60);
    }

    #[test]
    fn cards_window_bounds_a_large_outline_and_preserves_selected_rows() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        for index in 0..350 {
            let id = format!("bulk-card-{index}");
            workspace
                .synopsis_editors
                .insert(id.clone(), text_editor::Content::new());
            workspace.explorer.nodes.insert(
                id.clone(),
                HierarchyNode::new(
                    &id,
                    &format!("Bulk card {index}"),
                    "manuscript",
                    Some("manuscript"),
                    HierarchyNodeKind::Document,
                ),
            );
            workspace
                .explorer
                .nodes
                .get_mut("manuscript")
                .expect("fixture manuscript root")
                .children
                .push(id);
        }

        let viewport = workspace.cards().viewport_window(5, 1840.0, 800.0);
        let old_window = workspace.cards().item_window(5, 1840.0);
        assert!(viewport.rows.len() < 30);
        assert!(viewport.end - viewport.start < old_window.end - old_window.start);
        let total =
            viewport.rows.iter().map(|row| row.height).sum::<f32>() + viewport.bottom_padding;
        workspace.cards_scroll_offset = total * 0.5;
        let middle = workspace.cards().viewport_window(5, 1840.0, 800.0);
        assert!(middle.top_padding <= workspace.cards_scroll_offset);
        assert!(
            middle.top_padding + middle.rows.iter().map(|row| row.height).sum::<f32>()
                >= workspace.cards_scroll_offset + 800.0
        );
        workspace.cards_scroll_offset = 0.0;
        if std::env::var_os("PARCHMINT_MEASURE_CARDS").is_some() {
            let start = std::time::Instant::now();
            for _ in 0..100 {
                std::hint::black_box(workspace.cards().viewport_window(5, 1840.0, 800.0));
            }
            eprintln!(
                "OVERVIEW layout_100_ms={} mounted_items={} prior_fixed_window_items={}",
                start.elapsed().as_secs_f64() * 1000.0,
                viewport.end - viewport.start,
                old_window.end - old_window.start
            );
            workspace.update(ProjectMessage::BeginCardDrag {
                source_id: "bulk-card-0".into(),
                grab_offset: Point::new(20.0, 20.0),
                width: 320.0,
            });
            let mut update_ms = 0.0;
            let mut layout_ms = 0.0;
            let mut ghost_ms = 0.0;
            let mut view_ms = 0.0;
            for index in 0..40 {
                let destination = DragDestination::BeforeSibling(format!(
                    "bulk-card-{}",
                    if index % 2 == 0 { 20 } else { 30 }
                ));
                let start = std::time::Instant::now();
                workspace.update(ProjectMessage::PreviewHierarchyDrop {
                    surface: HierarchySurface::Cards,
                    destination: Some(destination),
                });
                update_ms += start.elapsed().as_secs_f64() * 1000.0;
                let start = std::time::Instant::now();
                std::hint::black_box(workspace.cards().viewport_window(5, 1840.0, 800.0));
                layout_ms += start.elapsed().as_secs_f64() * 1000.0;
                let start = std::time::Instant::now();
                std::hint::black_box(workspace.cards().item_by_id("bulk-card-0"));
                ghost_ms += start.elapsed().as_secs_f64() * 1000.0;
                let start = std::time::Instant::now();
                std::hint::black_box(crate::iced_project_surface::cards_grid(
                    &workspace,
                    crate::design_tokens::ParchMintTheme::new(
                        parchmint_preferences::ResolvedAppearance::Dark,
                    ),
                    1840.0,
                    800.0,
                ));
                view_ms += start.elapsed().as_secs_f64() * 1000.0;
            }
            eprintln!(
                "OVERVIEW drag_40_update_ms={update_ms} drag_40_layout_ms={layout_ms} drag_40_ghost_lookup_ms={ghost_ms} drag_40_view_ms={view_ms}"
            );
            workspace.update(ProjectMessage::CancelHierarchyDrag);
        }
        assert!(workspace.cards().is_virtualized());
        assert_eq!(workspace.cards().visible_item_count(), 354);
        assert_eq!(workspace.cards().windowed_items().len(), 47);
        let all_rows = workspace.cards().grid_rows(1, 840.0);
        let heights = all_rows.iter().map(|row| row.height).collect::<Vec<_>>();
        workspace.update(ProjectMessage::SetCardsScroll(heights[..300].iter().sum()));
        let window = workspace.cards().item_window(1, 840.0);
        let rows = workspace.cards().windowed_items();
        assert_eq!(window.start, 299);
        assert_eq!(rows.len(), 48);
        assert_eq!(rows.first().map(|item| item.node_id), Some("bulk-card-295"));
        assert_eq!(
            window.top_padding
                + window.rows.iter().map(|row| row.height).sum::<f32>()
                + window.bottom_padding,
            heights.iter().sum::<f32>()
        );
        let selected = rows[10].node_id.to_owned();

        workspace.update(ProjectMessage::SetCardsScroll(1_000_000.0));
        let final_window = workspace.cards().item_window(1, 840.0);
        let final_rows = workspace.cards().windowed_items();
        assert_eq!(final_window.start, 307);
        assert_eq!(final_rows.len(), 47);
        assert_eq!(
            final_rows.last().map(|item| item.node_id),
            Some("bulk-card-349")
        );

        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: selected.clone(),
            gesture: SelectionGesture::Replace,
        });
        assert!(
            workspace
                .cards()
                .windowed_items()
                .iter()
                .any(|item| item.node_id == selected && item.selected)
        );

        for columns in [2, 3, 6] {
            workspace.update(ProjectMessage::SetCardsScroll(0.0));
            let initial = workspace.cards().item_window(columns, 840.0);
            let total =
                initial.rows.iter().map(|row| row.height).sum::<f32>() + initial.bottom_padding;
            assert_eq!(initial.rows[0].end, 1, "groups occupy their own row");
            assert_eq!(initial.rows[1].start, 1);
            assert_eq!(initial.rows[1].end, 3, "only siblings share a row");
            assert_eq!(
                initial.rows[1].add_to.is_some(),
                columns > 2,
                "the creation placeholder uses the next free card cell"
            );
            workspace.update(ProjectMessage::SetCardsScroll(1_000_000.0));
            let last = workspace.cards().item_window(columns, 840.0);
            assert_eq!(last.end, 354);
            assert!(last.rows.len() <= CARDS_WINDOW_SIZE);
            assert_eq!(last.bottom_padding, 0.0);
            assert_eq!(
                last.top_padding + last.rows.iter().map(|row| row.height).sum::<f32>(),
                total
            );
        }
    }

    #[test]
    fn nested_cards_with_metadata_scroll_with_a_bounded_window() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        for field in 0..8 {
            let id = format!("field-{field}");
            workspace.settings.metadata_order.push(id.clone());
            workspace.settings.metadata_definitions.insert(
                id,
                MetadataDefinition {
                    label: format!("Field {field}"),
                    description: None,
                    applicability: MetadataFieldApplicability::GroupsAndDocuments,
                    text_kind: MetadataFieldTextKind::SingleLine,
                    default_value: None,
                    visible_on_cards: true,
                },
            );
        }
        for outer in 0..8 {
            let outer_id = format!("outer-{outer}");
            workspace.explorer.nodes.insert(
                outer_id.clone(),
                HierarchyNode::new(
                    &outer_id,
                    &format!("Part {outer}"),
                    "manuscript",
                    Some("manuscript"),
                    HierarchyNodeKind::Group,
                ),
            );
            workspace
                .explorer
                .nodes
                .get_mut("manuscript")
                .unwrap()
                .children
                .push(outer_id.clone());
            workspace.cards_expanded.insert(outer_id.clone());
            for middle in 0..4 {
                let middle_id = format!("middle-{outer}-{middle}");
                workspace.explorer.nodes.insert(
                    middle_id.clone(),
                    HierarchyNode::new(
                        &middle_id,
                        &format!("Act {middle}"),
                        "manuscript",
                        Some(&outer_id),
                        HierarchyNodeKind::Group,
                    ),
                );
                workspace
                    .explorer
                    .nodes
                    .get_mut(&outer_id)
                    .unwrap()
                    .children
                    .push(middle_id.clone());
                workspace.cards_expanded.insert(middle_id.clone());
                for inner in 0..2 {
                    let inner_id = format!("inner-{outer}-{middle}-{inner}");
                    workspace.explorer.nodes.insert(
                        inner_id.clone(),
                        HierarchyNode::new(
                            &inner_id,
                            &format!("Sequence {inner}"),
                            "manuscript",
                            Some(&middle_id),
                            HierarchyNodeKind::Group,
                        ),
                    );
                    workspace
                        .explorer
                        .nodes
                        .get_mut(&middle_id)
                        .unwrap()
                        .children
                        .push(inner_id.clone());
                    workspace.cards_expanded.insert(inner_id.clone());
                    for document in 0..16 {
                        let id = format!("document-{outer}-{middle}-{inner}-{document}");
                        let mut node = HierarchyNode::new(
                            &id,
                            &format!("Chapter {outer}.{middle}.{inner}.{document}"),
                            "manuscript",
                            Some(&inner_id),
                            HierarchyNodeKind::Document,
                        );
                        node.synopsis =
                            "A synopsis with enough text to occupy a line on the card.".to_owned();
                        workspace.explorer.nodes.insert(id.clone(), node);
                        workspace
                            .explorer
                            .nodes
                            .get_mut(&inner_id)
                            .unwrap()
                            .children
                            .push(id.clone());
                        workspace
                            .synopsis_editors
                            .insert(id.clone(), text_editor::Content::new());
                        for field in 0..8 {
                            workspace.metadata_values.insert(
                                (id.clone(), format!("field-{field}")),
                                format!(
                                    "Value {field} for chapter {outer}.{middle}.{inner}.{document}"
                                ),
                            );
                        }
                    }
                }
            }
        }
        let columns = crate::cards_layout::column_count(1400.0);
        let first = workspace.cards().viewport_window(columns, 1400.0, 800.0);
        assert!(first.end - first.start < 30);
        let counts = workspace.cards().word_counts;
        let total = first.bottom_padding + first.rows.iter().map(|row| row.height).sum::<f32>();
        let started = std::time::Instant::now();
        let mut mounted = 0;
        for step in 0..120 {
            workspace.update(ProjectMessage::SetCardsScroll(total * step as f32 / 120.0));
            let cards = workspace.cards();
            assert!(Rc::ptr_eq(&counts, &cards.word_counts));
            let window = cards.viewport_window(columns, 1400.0, 800.0);
            assert_eq!(window.generation, first.generation);
            mounted += window.end - window.start;
            std::hint::black_box(crate::iced_project_surface::cards_grid(
                &workspace,
                crate::design_tokens::ParchMintTheme::new(
                    parchmint_preferences::ResolvedAppearance::Dark,
                ),
                1400.0,
                800.0,
            ));
        }
        if std::env::var_os("PARCHMINT_MEASURE_CARDS").is_some() {
            eprintln!(
                "OVERVIEW nested_metadata_scroll_120_views_ms={} average_mounted_items={}",
                started.elapsed().as_secs_f64() * 1000.0,
                mounted / 120,
            );
            let layout = crate::ShellLayout::for_window(1400, 900);
            let theme = crate::design_tokens::ParchMintTheme::new(
                parchmint_preferences::ResolvedAppearance::Dark,
            );
            let started = std::time::Instant::now();
            for step in 0..120 {
                workspace.update(ProjectMessage::SetCardsScroll(total * step as f32 / 120.0));
                std::hint::black_box(crate::iced_project_surface::native_project_surface(
                    &workspace,
                    RibbonDestination::Cards,
                    theme,
                    iced::widget::Space::new().into(),
                    &layout,
                    [true; 3],
                    None,
                ));
            }
            eprintln!(
                "OVERVIEW nested_metadata_scroll_120_full_surfaces_ms={}",
                started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        workspace.editor_mut();
        assert!(!Rc::ptr_eq(&counts, &workspace.cards().word_counts));
    }

    #[test]
    fn history_window_geometry_preserves_checkpoint_identity_across_session_headings() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        let base_timestamp = 1_725_000_000_000_u64;
        workspace.history.checkpoints = (0..180)
            .map(|index| HistoryCheckpointRow {
                checkpoint_id: format!("checkpoint-{index}"),
                sequence: u64::try_from(index).expect("fixture index"),
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: Some(
                    base_timestamp
                        - u64::try_from(index / 10).expect("fixture session") * 40 * 60 * 1_000
                        - u64::try_from(index % 10).expect("fixture position") * 60 * 1_000,
                ),
            })
            .collect();
        let rows_before_window = 75.0;
        let headings_before_window = 8.0;
        let offset = rows_before_window
            * (HISTORY_CHECKPOINT_ROW_HEIGHT + HISTORY_TIMELINE_DIVIDER_HEIGHT)
            + headings_before_window * HISTORY_TIMELINE_HEADING_HEIGHT;

        workspace.update(ProjectMessage::SetHistoryScroll(offset));

        let window = workspace.history().checkpoint_window();
        let visible_ids = workspace
            .history()
            .windowed_checkpoints()
            .map(|checkpoint| checkpoint.checkpoint_id.clone())
            .collect::<Vec<_>>();
        assert_eq!(window.start, 75);
        assert_eq!(window.end, 135);
        assert_eq!(window.top_padding, offset);
        assert_eq!(
            visible_ids.first().map(String::as_str),
            Some("checkpoint-75")
        );
        assert_eq!(
            visible_ids.last().map(String::as_str),
            Some("checkpoint-134")
        );
        let timeline = workspace.history().timeline_window();
        assert_eq!(timeline.checkpoints.len(), HISTORY_CHECKPOINT_WINDOW_SIZE);
        assert_eq!(timeline.checkpoints[0].0.checkpoint_id, "checkpoint-75");
        assert!(timeline.checkpoints[0].1.is_none());
        assert!(timeline.checkpoints[1].1.is_none());
        assert_eq!(timeline.checkpoints[5].0.checkpoint_id, "checkpoint-80");
        assert!(timeline.checkpoints[5].1.is_some());

        assert_eq!(
            workspace.update(ProjectMessage::SelectHistoryCheckpoint(
                visible_ids[0].clone(),
            )),
            [ProjectEffect::PreviewHistory("checkpoint-75".to_owned())]
        );
        assert_eq!(
            workspace.history().selected_checkpoint_id(),
            Some("checkpoint-75")
        );
    }

    #[test]
    #[ignore = "opt-in large History timeline measurement"]
    fn history_timeline_warm_window_avoids_rewalking_large_checkpoint_lists() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::History);
        let count = 50_000;
        workspace.history.checkpoints = (0..count)
            .map(|index| HistoryCheckpointRow {
                checkpoint_id: format!("checkpoint-{index}"),
                sequence: u64::try_from(index).expect("fixture index"),
                category: HistoryCheckpointCategory::Autosave,
                affected_document_ids: Vec::new(),
                name: None,
                recorded_at_unix_millis: Some(
                    1_725_000_000_000_u64
                        - u64::try_from(index / 10).expect("fixture session") * 40 * 60 * 1_000
                        - u64::try_from(index % 10).expect("fixture position") * 60 * 1_000,
                ),
            })
            .collect();
        workspace.history.invalidate_timeline_layout();
        // First access builds the derived prefix index; repeated viewport moves
        // should use that index and materialize only the mounted rows.
        let _ = workspace.history().timeline_window();
        let started = std::time::Instant::now();
        for step in 0..120 {
            workspace.update(ProjectMessage::SetHistoryScroll(step as f32 * 9_000.0));
            let timeline = workspace.history().timeline_window();
            assert_eq!(timeline.checkpoints.len(), HISTORY_CHECKPOINT_WINDOW_SIZE);
        }
        let indexed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        if std::env::var_os("PARCHMINT_MEASURE_HISTORY").is_some() {
            fn legacy_heading(history: &HistoryState, checkpoint_id: &str) -> Option<String> {
                let mut previous = None;
                for checkpoint in history.visible_checkpoints() {
                    if checkpoint.checkpoint_id == checkpoint_id {
                        return starts_writing_session(previous, checkpoint).then(|| {
                            checkpoint.recorded_at_unix_millis.map_or_else(
                                || "Earlier versions".to_owned(),
                                writing_session_label,
                            )
                        });
                    }
                    previous = Some(checkpoint);
                }
                None
            }

            fn legacy_window(history: &HistoryState) -> HistoryCheckpointWindow {
                let mut top_padding = 0.0;
                let mut start = 0usize;
                let mut total_height = 0.0;
                let mut previous = None;
                let mut found_start = false;
                let mut visible_count = 0usize;
                for checkpoint in history.visible_checkpoints() {
                    let extent = history_checkpoint_extent(previous, checkpoint);
                    if !found_start && total_height + extent <= history.scroll_offset.max(0.0) {
                        start += 1;
                        top_padding += extent;
                    } else {
                        found_start = true;
                    }
                    total_height += extent;
                    visible_count += 1;
                    previous = Some(checkpoint);
                }
                let end = start
                    .saturating_add(HISTORY_CHECKPOINT_WINDOW_SIZE)
                    .min(visible_count);
                let mut visible_height = 0.0;
                let mut previous = None;
                for (index, checkpoint) in history.visible_checkpoints().enumerate() {
                    let extent = history_checkpoint_extent(previous, checkpoint);
                    if (start..end).contains(&index) {
                        visible_height += extent;
                    }
                    previous = Some(checkpoint);
                }
                HistoryCheckpointWindow {
                    start,
                    end,
                    top_padding,
                    bottom_padding: (total_height - top_padding - visible_height).max(0.0),
                }
            }

            let legacy_started = std::time::Instant::now();
            for step in 0..120 {
                workspace.update(ProjectMessage::SetHistoryScroll(step as f32 * 9_000.0));
                let history = workspace.history();
                let window = legacy_window(history);
                for checkpoint in history
                    .visible_checkpoints()
                    .skip(window.start)
                    .take(window.end.saturating_sub(window.start))
                {
                    std::hint::black_box(legacy_heading(history, &checkpoint.checkpoint_id));
                }
            }
            eprintln!(
                "HISTORY timeline_120_windows_50k indexed_ms={indexed_ms:.3} legacy_scan_ms={:.3}",
                legacy_started.elapsed().as_secs_f64() * 1_000.0,
            );
        }
    }

    #[test]
    fn pointer_drag_and_context_menu_cancel_without_dispatching_a_move() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::BeginHierarchyDrag {
            source_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SetDragDestination(Some(
            DragDestination::BeforeSibling("chapter-two".to_owned()),
        )));
        assert!(
            workspace
                .update(ProjectMessage::CancelHierarchyDrag)
                .is_empty()
        );
        assert_eq!(workspace.hierarchy_drag_source(), None);

        workspace.update(ProjectMessage::OpenHierarchyContextMenu {
            node_id: "chapter-two".to_owned(),
            point: Point::new(84.0, 12.0),
        });
        assert_eq!(workspace.hierarchy_context_menu(), Some("chapter-two"));
        assert_eq!(workspace.hierarchy_context_point(), Point::new(84.0, 12.0));
        assert_eq!(workspace.explorer().selected_ids(), ["chapter-two"]);
        workspace.update(ProjectMessage::CopySelection);
        assert_eq!(workspace.hierarchy_context_menu(), None);
    }

    #[test]
    fn hierarchy_rename_edits_inline_and_commits_only_when_submitted() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);

        assert!(
            workspace
                .update(ProjectMessage::BeginHierarchyRename(
                    "chapter-one".to_owned()
                ))
                .is_empty()
        );
        assert_eq!(
            workspace.hierarchy_rename(),
            Some(("chapter-one", "Chapter One"))
        );
        workspace.update(ProjectMessage::SetHierarchyRenameDraft(
            "Opening Scene".to_owned(),
        ));
        assert_eq!(
            workspace
                .explorer()
                .row("chapter-one")
                .map(|node| node.title),
            Some("Chapter One")
        );

        assert_eq!(
            workspace.update(ProjectMessage::CommitHierarchyRename),
            vec![ProjectEffect::CommitNodeTitle {
                node_id: "chapter-one".to_owned(),
                title: "Opening Scene".to_owned(),
            }]
        );
        assert_eq!(workspace.hierarchy_rename(), None);
        assert_eq!(
            workspace
                .explorer()
                .row("chapter-one")
                .map(|node| node.title),
            Some("Opening Scene")
        );
    }

    #[test]
    fn outline_counts_include_collapsed_descendants_and_live_edits_once() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        let mut outer = HierarchyNode::new(
            "act",
            "Act",
            "manuscript",
            Some("manuscript"),
            HierarchyNodeKind::Group,
        );
        outer.children.push("part-one".into());
        workspace.explorer.nodes.insert("act".into(), outer);
        workspace.explorer.nodes.get_mut("part-one").unwrap().parent = Some("act".into());
        workspace
            .explorer
            .nodes
            .get_mut("manuscript")
            .unwrap()
            .children[0] = "act".into();
        workspace.explorer.expanded.remove("part-one");
        workspace
            .editor
            .update(EditorMessage::SetDocumentWordCount {
                document_id: "research-notes".into(),
                words: 99,
            });
        let counts = workspace.outline_word_counts();
        assert_eq!(counts["part-one"], 779);
        assert_eq!(counts["act"], 779);
        assert_eq!(counts["manuscript"], 779);
        assert_eq!(counts["research"], 99);
        workspace
            .explorer
            .select("part-one", SelectionGesture::Replace);
        workspace
            .explorer
            .select("chapter-one", SelectionGesture::Additive);
        assert_eq!(workspace.selected_outline_words(), 779);
        workspace.editor.update_live_counts(
            EditorPane::Primary,
            "chapter-one".into(),
            500,
            None,
            true,
        );
        assert_eq!(workspace.outline_word_counts()["part-one"], 867);
        assert_eq!(workspace.selected_outline_words(), 867);
        let card = workspace
            .cards()
            .items()
            .into_iter()
            .find(|item| item.node_id == "chapter-one")
            .unwrap();
        assert_eq!(card.words, 500);
    }

    #[test]
    fn created_hierarchy_is_only_persisted_after_the_name_is_confirmed() {
        let parent = parchmint_domain::NodeId::manuscript_root();
        let parent_id = stable_id_string(parent.as_bytes());
        let project = Project::new(parchmint_domain::ProjectId::from_bytes([0x71; 16]));
        let initial = ProjectSnapshot {
            project: project.clone(),
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        };
        let mut workspace = ProjectWorkspace::from_snapshot(&initial);

        assert!(
            workspace
                .update(ProjectMessage::RequestCreateHierarchy {
                    parent_id: parent_id.clone(),
                    kind: HierarchyItemKind::Group
                })
                .is_empty()
        );
        workspace.reconcile_snapshot(&initial);
        assert_eq!(
            workspace.hierarchy_rename(),
            Some((CREATION_DRAFT_ID, "New Group"))
        );
        assert_eq!(
            workspace.update(ProjectMessage::CommitHierarchyRename),
            [ProjectEffect::CreateHierarchy {
                parent_id: parent_id.clone(),
                kind: HierarchyItemKind::Group,
                title: "New Group".into()
            }]
        );

        let created_node = parchmint_domain::NodeId::from_bytes([0x72; 16]);
        let created = parchmint_domain::apply_project_command(
            &project,
            project.revision,
            parchmint_domain::ProjectCommand::create_group(created_node, parent, 0, "New Group"),
        )
        .expect("create group snapshot")
        .project;
        let created_id = stable_id_string(created_node.as_bytes());
        workspace.reconcile_snapshot(&ProjectSnapshot {
            project: created,
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        });

        assert_eq!(workspace.hierarchy_rename(), None);
        assert_eq!(
            workspace.take_completed_hierarchy_creation(),
            Some((created_id.clone(), true))
        );
        assert_eq!(workspace.explorer().selected_ids(), [created_id.as_str()]);
        assert!(workspace.explorer().is_expanded(&parent_id));
    }

    #[test]
    fn created_document_is_only_persisted_after_the_name_is_confirmed() {
        let parent = parchmint_domain::NodeId::manuscript_root();
        let parent_id = stable_id_string(parent.as_bytes());
        let project = Project::new(parchmint_domain::ProjectId::from_bytes([0x73; 16]));
        let mut workspace = ProjectWorkspace::from_snapshot(&ProjectSnapshot {
            project: project.clone(),
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        });
        workspace.update(ProjectMessage::RequestCreateHierarchy {
            parent_id: parent_id.clone(),
            kind: HierarchyItemKind::Document,
        });

        assert_eq!(
            workspace.hierarchy_rename(),
            Some((CREATION_DRAFT_ID, "Untitled"))
        );
        assert_eq!(
            workspace.update(ProjectMessage::CommitHierarchyRename),
            [ProjectEffect::CreateHierarchy {
                parent_id: parent_id.clone(),
                kind: HierarchyItemKind::Document,
                title: "Untitled".into()
            }]
        );

        let created_node = parchmint_domain::NodeId::from_bytes([0x74; 16]);
        let created = parchmint_domain::apply_project_command(
            &project,
            project.revision,
            parchmint_domain::ProjectCommand::create_document(
                created_node,
                parchmint_domain::DocumentId::from_bytes([0x75; 16]),
                parent,
                0,
                "Untitled",
            ),
        )
        .expect("create document snapshot")
        .project;
        let created_id = stable_id_string(created_node.as_bytes());
        workspace.reconcile_snapshot(&ProjectSnapshot {
            project: created,
            document_summaries: Vec::new(),
            documents: Vec::new(),
            styles_css: String::new(),
        });

        assert_eq!(workspace.hierarchy_rename(), None);
        assert_eq!(
            workspace.take_completed_hierarchy_creation(),
            Some((created_id.clone(), true))
        );
        assert_eq!(workspace.explorer().selected_ids(), [created_id.as_str()]);
    }

    #[test]
    fn escape_discards_new_document_and_group_without_a_persistent_mutation() {
        for kind in [HierarchyItemKind::Document, HierarchyItemKind::Group] {
            let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
            let before = workspace.explorer.nodes.len();
            assert!(
                workspace
                    .update(ProjectMessage::RequestCreateHierarchy {
                        parent_id: "part-one".into(),
                        kind
                    })
                    .is_empty()
            );
            workspace.update(ProjectMessage::SetHierarchyRenameDraft(
                "Unconfirmed name".into(),
            ));
            assert!(
                workspace
                    .update(ProjectMessage::CancelHierarchyRename)
                    .is_empty()
            );
            assert_eq!(workspace.explorer.nodes.len(), before);
            assert!(workspace.hierarchy_rename().is_none());
            assert!(workspace.pending_hierarchy_creation.is_none());
            assert!(
                workspace
                    .update(ProjectMessage::CommitHierarchyRename)
                    .is_empty()
            );
        }
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::BeginHierarchyRename("chapter-one".into()));
        workspace.update(ProjectMessage::SetHierarchyRenameDraft("Not saved".into()));
        assert!(
            workspace
                .update(ProjectMessage::CancelHierarchyRename)
                .is_empty()
        );
        assert_eq!(
            workspace.explorer.row("chapter-one").unwrap().title,
            "Chapter One"
        );
    }

    #[test]
    fn project_undo_and_redo_are_explicit_project_effects() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);

        assert_eq!(
            workspace.update(ProjectMessage::UndoProject),
            [ProjectEffect::UndoProject]
        );
        assert_eq!(
            workspace.update(ProjectMessage::RedoProject),
            [ProjectEffect::RedoProject]
        );
    }

    #[test]
    fn group_clipboard_survives_navigation_and_cut_clears_only_on_completion() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "part-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-three".to_owned(),
            gesture: SelectionGesture::Additive,
        });
        assert!(workspace.update(ProjectMessage::CopySelection).is_empty());
        assert_eq!(
            workspace.tree_clipboard_kind(),
            Some(TreeClipboardKind::Copy)
        );
        workspace.update(ProjectMessage::ShowGlobalSearch);
        workspace.update(ProjectMessage::ShowExplorer);
        assert_eq!(
            workspace.update(ProjectMessage::PasteSelection {
                destination: DragDestination::IntoGroup("research".to_owned()),
            }),
            [ProjectEffect::PasteCopiedSubtrees {
                node_ids: vec!["part-one".to_owned(), "chapter-three".to_owned()],
                destination: DragDestination::IntoGroup("research".to_owned()),
            }]
        );
        assert!(workspace.update(ProjectMessage::CutSelection).is_empty());
        assert!(workspace.explorer().is_cut_pending("part-one"));
        assert!(workspace.explorer().is_cut_pending("chapter-three"));
        assert_eq!(
            workspace.tree_clipboard_kind(),
            Some(TreeClipboardKind::Cut)
        );
        assert_eq!(
            workspace.update(ProjectMessage::PasteSelection {
                destination: DragDestination::IntoGroup("research".to_owned()),
            }),
            [ProjectEffect::PasteCutSubtrees {
                node_ids: vec!["part-one".to_owned(), "chapter-three".to_owned()],
                destination: DragDestination::IntoGroup("research".to_owned()),
            }]
        );
        assert!(workspace.explorer().is_cut_pending("part-one"));
        workspace.complete_tree_paste(TreeClipboardKind::Cut);
        assert!(!workspace.explorer().is_cut_pending("part-one"));
        assert_eq!(workspace.tree_clipboard_kind(), None);
    }

    #[test]
    fn clipboard_paste_destination_uses_selected_container_or_document() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "part-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        assert_eq!(
            workspace.clipboard_paste_destination(),
            Some(DragDestination::IntoGroup("part-one".to_owned()))
        );

        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        assert_eq!(
            workspace.clipboard_paste_destination(),
            Some(DragDestination::AfterSibling("chapter-one".to_owned()))
        );
    }

    #[test]
    fn new_project_session_rejects_the_previous_tree_clipboard_payload() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::CopySelection);
        workspace.begin_session(38, 1);

        assert_eq!(workspace.tree_clipboard_kind(), None);
        assert!(
            workspace
                .update(ProjectMessage::PasteSelection {
                    destination: DragDestination::IntoGroup("research".to_owned()),
                })
                .is_empty()
        );
    }

    #[test]
    fn copied_roots_become_the_selection_without_consuming_the_copy_payload() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::CopySelection);

        workspace.select_tree_roots(&["chapter-three".to_owned(), "research-notes".to_owned()]);
        workspace.complete_tree_paste(TreeClipboardKind::Copy);

        assert_eq!(
            workspace.explorer().selected_ids(),
            ["chapter-three", "research-notes"]
        );
        assert_eq!(
            workspace.tree_clipboard_kind(),
            Some(TreeClipboardKind::Copy)
        );
    }

    #[test]
    fn research_documents_open_in_the_editor() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        assert_eq!(
            workspace.update(ProjectMessage::OpenHierarchyNode(
                "research-notes".to_owned()
            )),
            [ProjectEffect::OpenDocumentInPrimary(
                "research-notes".to_owned()
            )]
        );
        assert_eq!(
            workspace
                .editor()
                .pane(EditorPane::Primary)
                .active_document(),
            Some("research-notes")
        );
    }

    #[test]
    fn explorer_previews_replace_only_the_unpinned_primary_tab() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);

        workspace.update(ProjectMessage::PreviewHierarchyNode(
            "chapter-three".to_owned(),
        ));
        workspace.update(ProjectMessage::PreviewHierarchyNode(
            "chapter-two".to_owned(),
        ));

        let primary = workspace.editor().pane(EditorPane::Primary);
        assert_eq!(primary.tabs().len(), 2);
        assert_eq!(primary.active_document(), Some("chapter-two"));
        assert!(primary.tabs()[1].is_preview());

        workspace.update(ProjectMessage::OpenHierarchyNode("chapter-two".to_owned()));
        workspace.update(ProjectMessage::PreviewHierarchyNode(
            "chapter-three".to_owned(),
        ));

        let primary = workspace.editor().pane(EditorPane::Primary);
        assert_eq!(
            primary.tabs().iter().map(TabSpec::id).collect::<Vec<_>>(),
            ["chapter-one", "chapter-two", "chapter-three"]
        );
        assert!(!primary.tabs()[1].is_preview());
        assert!(primary.tabs()[2].is_preview());
    }

    #[test]
    fn reselecting_the_active_explorer_document_does_not_request_a_remount() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);

        assert_eq!(
            workspace.update(ProjectMessage::PreviewHierarchyNode(
                "chapter-two".to_owned()
            )),
            [ProjectEffect::OpenDocumentInPrimary(
                "chapter-two".to_owned()
            )]
        );
        assert!(
            workspace
                .update(ProjectMessage::PreviewHierarchyNode(
                    "chapter-two".to_owned()
                ))
                .is_empty()
        );
    }

    #[test]
    fn save_completion_for_an_older_captured_revision_leaves_later_edits_dirty() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let ticket = workspace.begin_task(ProjectTask::Save {
            through_revision: 1,
        });
        workspace.update(ProjectMessage::MarkDirty(2));
        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::SavedThrough(1),
            ))
        );
        assert_eq!(
            workspace.save().state(),
            SaveState::Dirty {
                current_revision: 2
            }
        );
    }

    #[test]
    fn failed_async_work_uses_the_shared_error_modal_without_exposing_technical_detail() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let ticket = workspace.begin_task(ProjectTask::Export { source_revision: 1 });

        assert!(
            workspace.accept_completion(ProjectTaskCompletion::for_ticket(
                ticket,
                ProjectTaskPayload::Failed(
                    "export writer rejected /private/author-notes".to_owned()
                ),
            ))
        );
        assert!(matches!(
            workspace.modal(),
            Some(ProjectModal::Error { title, detail })
                if title == "Couldn't export your project"
                    && !detail.contains("author-notes")
        ));
    }

    #[test]
    fn direct_save_failures_use_the_shared_error_modal() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SaveFailed(
            "filesystem unavailable".to_owned(),
        ));

        assert!(matches!(
            workspace.modal(),
            Some(ProjectModal::Error { title, .. }) if title == "Couldn't save changes"
        ));
    }

    #[test]
    fn card_activation_mounts_the_document_in_the_editor_workspace() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::ActivateCard("chapter-three".to_owned()));
        assert_eq!(
            workspace
                .editor()
                .pane(EditorPane::Primary)
                .active_document(),
            Some("chapter-three")
        );
    }

    #[test]
    fn cards_selection_is_shared_with_the_inspector_context() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "part-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        assert!(
            workspace
                .cards()
                .windowed_items()
                .iter()
                .any(|item| item.node_id == "part-one" && item.selected)
        );
        assert_eq!(workspace.explorer().selected_ids(), ["part-one"]);
    }

    #[test]
    fn opening_project_search_closes_the_focused_document_find_bar() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        let view = workspace.editor().pane(EditorPane::Primary).view();
        workspace.editor_mut().update(EditorMessage::OpenLocalFind);
        assert!(workspace.editor().local_search(view).is_open());

        workspace.update(ProjectMessage::ShowGlobalSearch);

        assert_eq!(workspace.sidebar_surface(), SidebarSurface::GlobalSearch);
        assert!(!workspace.editor().local_search(view).is_open());
    }

    #[test]
    fn global_search_marks_the_navigated_result_until_the_query_changes() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::GlobalSearch);

        let effects = workspace.update(ProjectMessage::NavigateGlobalSearchResult(
            "chapter-one-match-1".to_owned(),
        ));
        assert!(matches!(
            effects.as_slice(),
            [ProjectEffect::NavigateSearchResult { match_id, .. }]
                if match_id == "chapter-one-match-1"
        ));
        assert_eq!(
            workspace.global_search().active_match_id(),
            Some("chapter-one-match-1")
        );

        workspace.update(ProjectMessage::SetGlobalSearchQuery("harbor".to_owned()));
        assert_eq!(workspace.global_search().active_match_id(), None);
    }

    #[test]
    fn focusing_an_editor_document_reveals_its_collapsed_explorer_ancestors() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::ToggleHierarchyExpanded(
            "part-one".to_owned(),
        ));
        workspace
            .editor_mut()
            .update(EditorMessage::FocusPane(EditorPane::Companion));

        workspace.reveal_focused_editor_document();

        assert_eq!(workspace.explorer().selected_ids(), ["chapter-two"]);
        assert!(workspace.explorer().is_expanded("part-one"));
    }

    #[test]
    fn collapsing_a_group_moves_hidden_selection_to_the_visible_group() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });

        workspace.update(ProjectMessage::ToggleHierarchyExpanded(
            "part-one".to_owned(),
        ));

        assert_eq!(workspace.explorer().selected_ids(), ["part-one"]);
        assert!(
            !workspace
                .explorer()
                .row("part-one")
                .expect("collapsed group row")
                .expanded
        );
    }

    #[test]
    fn explorer_arrow_navigation_moves_only_through_visible_rows_and_enters_groups() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "part-one".to_owned(),
            gesture: SelectionGesture::Replace,
        });
        workspace.update(ProjectMessage::ToggleHierarchyExpanded(
            "part-one".to_owned(),
        ));

        workspace.update(ProjectMessage::NavigateExplorer(ExplorerNavigation::Next));
        assert_eq!(workspace.explorer().selected_ids(), ["chapter-three"]);

        workspace.update(ProjectMessage::NavigateExplorer(
            ExplorerNavigation::Previous,
        ));
        assert_eq!(workspace.explorer().selected_ids(), ["part-one"]);
        workspace.update(ProjectMessage::NavigateExplorer(
            ExplorerNavigation::ExpandOrFirstChild,
        ));
        assert!(workspace.explorer().is_expanded("part-one"));
        workspace.update(ProjectMessage::NavigateExplorer(
            ExplorerNavigation::ExpandOrFirstChild,
        ));
        assert_eq!(workspace.explorer().selected_ids(), ["chapter-one"]);
        workspace.update(ProjectMessage::NavigateExplorer(
            ExplorerNavigation::CollapseOrParent,
        ));
        assert_eq!(workspace.explorer().selected_ids(), ["part-one"]);
    }

    #[test]
    fn opening_outline_fields_prepares_append_or_replacement() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::SetSynopsis {
            node_id: "chapter-one".into(),
            synopsis: "Existing synopsis".into(),
        });
        workspace.update(ProjectMessage::BeginOutlineField {
            node_id: "chapter-one".into(),
            field_id: None,
        });
        workspace.update(ProjectMessage::EditSynopsis {
            node_id: "chapter-one".into(),
            action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
        });
        assert_eq!(
            workspace.explorer().synopsis("chapter-one"),
            Some("Existing synopsis!")
        );
        workspace.update(ProjectMessage::SetMetadataValue {
            node_id: "chapter-one".into(),
            field_id: "field-17".into(),
            value: "Original".into(),
        });
        workspace.update(ProjectMessage::BeginOutlineField {
            node_id: "chapter-one".into(),
            field_id: Some("field-17".into()),
        });
        assert_eq!(
            workspace
                .metadata_editor("chapter-one", "field-17")
                .unwrap()
                .selection()
                .as_deref(),
            Some("Original")
        );
    }

    #[test]
    fn inline_editors_keep_only_the_current_card_mounted() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        assert!(workspace.synopsis_editors.is_empty());
        workspace.update(ProjectMessage::BeginOutlineField {
            node_id: "chapter-one".into(),
            field_id: None,
        });
        assert_eq!(workspace.synopsis_editors.len(), 1);
        workspace.update(ProjectMessage::EndOutlineField {
            node_id: "chapter-one".into(),
            field_id: None,
        });
        assert!(workspace.synopsis_editors.is_empty());

        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-one".into(),
            gesture: SelectionGesture::Replace,
        });
        workspace.sync_metadata_editors();
        assert!(!workspace.metadata_editors.is_empty());
        assert!(
            workspace
                .metadata_editors
                .keys()
                .all(|(node, _)| node == "chapter-one")
        );
        workspace.update(ProjectMessage::SelectHierarchy {
            node_id: "chapter-two".into(),
            gesture: SelectionGesture::Replace,
        });
        assert!(
            workspace
                .metadata_editors
                .keys()
                .all(|(node, _)| node == "chapter-two")
        );
    }

    #[test]
    fn history_tree_group_filter_clears_when_selecting_a_document_or_project() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Cards);
        workspace.update(ProjectMessage::SetHistoryGroupFilter("part-one".into()));
        assert_eq!(workspace.history.group_filter.as_deref(), Some("part-one"));
        workspace.update(ProjectMessage::SetHistoryDocumentFilter(None));
        assert!(workspace.history.group_filter.is_none());
    }

    #[test]
    fn assistant_provider_changes_reset_nondefault_models_and_clear_only_changed_provider_keys() {
        use parchmint_preferences::{AssistantPreferences, AssistantProvider};

        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);
        workspace.update(ProjectMessage::SetAssistantModel(
            "gpt-custom-selection".into(),
        ));
        workspace.update(ProjectMessage::SetAssistantKey(AssistantSecretDraft::new(
            "unsaved-openai-key".into(),
        )));
        let old_profile = workspace.assistant_settings().profile.clone();
        workspace.assistant_settings_mut().models_profile = Some(old_profile);
        workspace.update(ProjectMessage::SetAssistantProvider(
            AssistantProvider::Anthropic,
        ));
        let settings = workspace.assistant_settings();
        assert_eq!(
            settings.profile.model,
            parchmint_preferences::DEFAULT_ANTHROPIC_MODEL
        );
        assert!(settings.key.expose().is_empty());
        assert_ne!(settings.models_profile.as_ref(), Some(&settings.profile));

        workspace.update(ProjectMessage::SetAssistantModel(
            "claude-custom-selection".into(),
        ));
        workspace.update(ProjectMessage::SetAssistantKey(AssistantSecretDraft::new(
            "unsaved-anthropic-key".into(),
        )));
        workspace.update(ProjectMessage::SetAssistantProvider(
            AssistantProvider::Anthropic,
        ));
        assert_eq!(
            workspace.assistant_settings().profile.model,
            "claude-custom-selection"
        );
        assert_eq!(
            workspace.assistant_settings().key.expose(),
            "unsaved-anthropic-key"
        );

        workspace.update(ProjectMessage::SetAssistantProvider(
            AssistantProvider::OpenAi,
        ));
        assert_eq!(
            workspace.assistant_settings().profile.model,
            AssistantPreferences::default().model
        );
        assert!(workspace.assistant_settings().key.expose().is_empty());
        assert!(workspace.assistant_settings().dirty);
    }

    #[test]
    fn synopsis_editor_preserves_multiline_text_and_commits_only_edits() {
        let mut workspace = ProjectWorkspace::from_fixture(ProjectFixture::Explorer);

        assert!(
            workspace
                .update(ProjectMessage::EditSynopsis {
                    node_id: "chapter-one".to_owned(),
                    action: text_editor::Action::Move(text_editor::Motion::End),
                })
                .is_empty()
        );

        let effects = workspace.update(ProjectMessage::EditSynopsis {
            node_id: "chapter-one".to_owned(),
            action: text_editor::Action::Edit(text_editor::Edit::Enter),
        });
        let [ProjectEffect::CommitSynopsis { node_id, synopsis }] = effects.as_slice() else {
            panic!("a multiline synopsis edit must use the existing persistence effect");
        };
        assert_eq!(node_id, "chapter-one");
        assert!(synopsis.contains('\n'));
        assert_eq!(
            workspace.explorer().synopsis("chapter-one"),
            Some(synopsis.as_str())
        );
    }
}
