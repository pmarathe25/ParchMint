//! Stable, non-visual targets used by the headless interaction harness.
//!
//! Iced's current test selector can query widget IDs but not accessible names
//! or roles. These IDs preserve the production widget tree and let the harness
//! synthesize real pointer and keyboard input without depending on geometry.

use iced::{
    Element,
    widget::{Id, container},
};

use crate::{EditorPane, RibbonDestination};

/// A stable target in the production desktop surface.
///
/// Keys identify controls, never author-visible titles, so renaming content or
/// translating labels does not invalidate an interaction workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessTarget {
    Ribbon(RibbonDestination),
    ProjectMenu,
    GlobalReplaceToggle,
    ExplorerSearch,
    ExplorerRename,
    CardsList,
    HistoryTimeline,
    HistoryComparison,
    GitHubCopyCode,
    GitHubCombinedChapter,
    GlobalSearchQuery,
    GlobalSearchResults,
    GlobalSearchMatch(usize),
    GlobalReplacement,
    GlobalReplacementReview,
    ModalCancel,
    ModalConfirm,
    EditorPrimary,
    EditorCompanion,
    InspectorTitle,
    InspectorSynopsis,
    MetadataFieldName,
    AddComment,
    AttachAssistantSelection,
    ResearchNoteBody,
    ResearchNoteTitle,
    AssistantSaveNote(usize),
    CommentDraft,
    CommentEdit,
    CommentReply,
    Bold,
    Link,
    ParagraphStyle,
    FormattingMenu,
    FontFamily,
    Alignment,
    LineSpacing,
    FontSize,
    ManageStyles,
    CreateStyle,
    CreateMetadataField,
    DeleteMetadataField(usize),
    ManageMetadata,
    ListMenu,
    ListBulleted,
    ListNumbered,
    OverviewAdd,
    OverviewAddGroup,
    BreakMenu,
    LocalFind(EditorPane),
    LocalReplace(EditorPane),
    TabOverflow(EditorPane),
    NewTab(EditorPane),
    DraftTitle,
    ExportBrowse,
    ExportStart,
    ExportTitles,
    StyleInheritance,
    StyleFontFamily,
    StyleFontSize,
    ToggleCompanion,
    PaneFocus(EditorPane),
    ToggleExplorer,
    ToggleInspector,
    AssistantNavigation,
    NotesNavigation,
    AssistantConversationPicker,
    AssistantConversationSearch,
    AssistantConversationRow(usize),
    AssistantNewConversation,
    AssistantConversationMenu,
    AssistantConversationName,
    AssistantMode,
    AssistantContext,
    AssistantModelPicker,
    AssistantSystemPrompt,
    AssistantScope,
    AssistantDraft,
    AssistantHistory,
    AssistantLatest,
    AssistantSubmit,
    AssistantAddSource,
    AssistantReference(usize),
    CommentMenu(usize),
    NoteDelete(usize),
}

impl HarnessTarget {
    pub(crate) fn id(self) -> Id {
        Id::new(match self {
            Self::ProjectMenu => "harness.project-menu",
            Self::GlobalReplaceToggle => "harness.global-search.replace-toggle",
            Self::Ribbon(RibbonDestination::Editor) => "harness.ribbon.editor",
            Self::Ribbon(RibbonDestination::Cards) => "harness.ribbon.cards",
            Self::Ribbon(RibbonDestination::History) => "harness.ribbon.history",
            Self::Ribbon(RibbonDestination::RecentlyDeleted) => "harness.ribbon.recently-deleted",
            Self::Ribbon(RibbonDestination::Export) => "harness.ribbon.export",
            Self::Ribbon(RibbonDestination::Settings) => "harness.ribbon.settings",
            Self::Ribbon(RibbonDestination::GlobalSearch) => "harness.ribbon.global-search",
            Self::ExplorerSearch => "harness.explorer.search",
            Self::ExplorerRename => "harness.explorer.rename",
            Self::CardsList => "harness.cards.list",
            Self::HistoryTimeline => "harness.history.timeline",
            Self::HistoryComparison => "harness.history.comparison",
            Self::GitHubCopyCode => "harness.github.copy-code",
            Self::GitHubCombinedChapter => "harness.github.combined-chapter",
            Self::GlobalSearchQuery => "global-search-query",
            Self::GlobalSearchResults => "global-search-results",
            Self::GlobalSearchMatch(index) => return format!("global-search-match-{index}").into(),
            Self::GlobalReplacement => "global-search-replacement",
            Self::GlobalReplacementReview => "harness.global-search.review-replacement",
            Self::ModalCancel => "parchmint-focus-modal-cancel",
            Self::ModalConfirm => "parchmint-focus-modal-confirm",
            Self::EditorPrimary => "harness.editor.primary",
            Self::EditorCompanion => "harness.editor.companion",
            Self::InspectorTitle => "harness.inspector.title",
            Self::InspectorSynopsis => "harness.inspector.synopsis",
            Self::MetadataFieldName => "harness.settings.metadata-field-name",
            Self::AttachAssistantSelection => "harness.assistant.attach-selection",
            Self::AssistantSaveNote(index) => {
                return format!("harness.assistant.save-note.{index}").into();
            }
            Self::ResearchNoteBody => "harness.assistant.note-body",
            Self::ResearchNoteTitle => "harness.assistant.note-title",
            Self::AddComment => "harness.editor.add-comment",
            Self::CommentDraft => "harness.comment.draft",
            Self::CommentEdit => "harness.comment.edit",
            Self::CommentReply => "harness.comment.reply",
            Self::Bold => "harness.editor.bold",
            Self::Link => "harness.editor.link",
            Self::ParagraphStyle => "harness.editor.paragraph-style",
            Self::Alignment => "harness.alignment",
            Self::LineSpacing => "harness.line-spacing",
            Self::FormattingMenu => "harness.editor.formatting-menu",
            Self::FontFamily => "harness.editor.font-family",
            Self::FontSize => "harness.editor.font-size",
            Self::CreateStyle => "harness.styles.create",
            Self::CreateMetadataField => "harness.metadata.create",
            Self::DeleteMetadataField(index) => {
                return format!("harness.metadata.delete.{index}").into();
            }
            Self::ManageStyles => "harness.editor.manage-styles",
            Self::ManageMetadata => "harness.overview.manage-metadata",
            Self::ListBulleted => "list-bulleted",
            Self::ListNumbered => "list-numbered",
            Self::OverviewAdd => "overview-add",
            Self::OverviewAddGroup => "overview-add-group",
            Self::ListMenu => "harness.editor.list-menu",
            Self::BreakMenu => "harness.editor.break-menu",
            Self::LocalFind(EditorPane::Primary) => "harness.local-find.primary",
            Self::LocalFind(EditorPane::Companion) => "harness.local-find.companion",
            Self::LocalReplace(EditorPane::Primary) => "harness.local-replace.primary",
            Self::LocalReplace(EditorPane::Companion) => "harness.local-replace.companion",
            Self::TabOverflow(EditorPane::Primary) => "harness.tab-overflow.primary",
            Self::TabOverflow(EditorPane::Companion) => "harness.tab-overflow.companion",
            Self::NewTab(EditorPane::Primary) => "harness.new-tab.primary",
            Self::NewTab(EditorPane::Companion) => "harness.new-tab.companion",
            Self::DraftTitle => "harness.draft.title",
            Self::ExportBrowse => "harness.export.browse",
            Self::ExportStart => "harness.export.start",
            Self::ExportTitles => "harness.export.titles",
            Self::StyleFontFamily => "style-property-FontFamily",
            Self::StyleFontSize => "style-property-FontSizePoints",
            Self::StyleInheritance => "harness.settings.style-inheritance",
            Self::ToggleCompanion => "harness.toggle-companion",
            Self::PaneFocus(EditorPane::Primary) => "harness.pane-focus.primary",
            Self::PaneFocus(EditorPane::Companion) => "harness.pane-focus.companion",
            Self::ToggleExplorer => "harness.toggle-explorer",
            Self::ToggleInspector => "harness.toggle-inspector",
            Self::AssistantNavigation => "harness.assistant.navigation",
            Self::NotesNavigation => "harness.notes.navigation",
            Self::AssistantConversationPicker => "harness.assistant.conversation-picker",
            Self::AssistantConversationSearch => "harness.assistant.conversation-search",
            Self::AssistantConversationRow(index) => {
                return format!("harness.assistant.conversation-row.{index}").into();
            }
            Self::AssistantNewConversation => "harness.assistant.new-conversation",
            Self::AssistantConversationMenu => "harness.assistant.conversation-menu",
            Self::AssistantConversationName => "harness.assistant.conversation-name",
            Self::AssistantMode => "harness.assistant.mode",
            Self::AssistantContext => "harness.assistant.context",
            Self::AssistantModelPicker => "harness.assistant.model-picker",
            Self::AssistantSystemPrompt => "harness.assistant.system-prompt",
            Self::AssistantScope => "harness.assistant.scope",
            Self::AssistantDraft => "harness.assistant.draft",
            Self::AssistantHistory => "harness.assistant.history",
            Self::AssistantLatest => "harness.assistant.latest",
            Self::AssistantSubmit => "harness.assistant.submit",
            Self::AssistantAddSource => "harness.assistant.add-source",
            Self::AssistantReference(index) => {
                return format!("harness.assistant.reference.{index}").into();
            }
            Self::NoteDelete(index) => return format!("harness.note.delete.{index}").into(),
            Self::CommentMenu(index) => return format!("harness.comment.menu.{index}").into(),
        })
    }
}

/// Preserves a control's layout and behavior while giving it a stable test ID.
pub(crate) fn target<'a, Message>(
    target: HarnessTarget,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message>
where
    Message: 'a,
{
    target_id(target.id(), content)
}

/// Preserves a control's layout and behavior while giving it a dynamic stable
/// test ID derived from a serialized domain node ID.
pub(crate) fn target_id<'a, Message>(
    id: Id,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message>
where
    Message: 'a,
{
    container(content).id(id).into()
}

pub(crate) fn assistant_send_guard_id() -> Id {
    Id::new("parchmint.assistant.send")
}

pub(crate) fn explorer_row_id(node_id: &str) -> Id {
    format!("harness.explorer.node.{node_id}").into()
}

pub(crate) fn card_id(node_id: &str) -> Id {
    format!("harness.cards.node.{node_id}").into()
}

pub(crate) fn card_disclosure_id(node_id: &str) -> Id {
    format!("harness.cards.disclosure.{node_id}").into()
}

pub(crate) fn history_checkpoint_id(checkpoint_id: &str) -> Id {
    format!("harness.history.checkpoint.{checkpoint_id}").into()
}

/// Identifies one rendered tab without depending on its author-visible title.
pub(crate) fn editor_tab_id(pane: EditorPane, document_id: &str) -> Id {
    let pane = match pane {
        EditorPane::Primary => "primary",
        EditorPane::Companion => "companion",
    };
    format!("harness.editor.tab.{pane}.{document_id}").into()
}
