//! Session-authorized execution boundary for project and editor workspace effects.
//!
//! UI IDs are resolved only through maps derived from an authoritative snapshot.
//! This module never interprets user-controlled strings as typed domain IDs.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "diagnostics")]
use std::time::Instant;

use parchmint_application::{
    ApplicationError, CreateDocumentWorkflow, CreateResearchDocumentWorkflow,
    DeleteSubtreesWorkflow, DuplicateSubtreesWorkflow, MoveNodeWorkflow, MoveNodesWorkflow,
};
#[cfg(feature = "diagnostics")]
use parchmint_diagnostics::{self as diagnostics, Level as DiagnosticLevel};
use parchmint_domain::{
    DocumentId, MetadataFieldId, NodeId, NodeKind, ProjectCommand, ProjectRevision, StyleId,
    apply_project_command,
};
use parchmint_editor_api::{
    CanonicalDocumentLoad, CommentId, DocumentPosition, EditorSelection,
    SearchDecoration as AdapterSearchDecoration, SpellcheckDecoration as AdapterSpellDecoration,
    StyleCatalogProjection, ViewId,
};
use parchmint_preferences::{AppearanceMode, PreferenceCommand, ThemeSnapshot};
use parchmint_ui_api::{ProjectSaveKind, ProjectSnapshot, ProjectUiPorts};

use crate::{
    DragDestination, EditorCommand, EditorEffect, EditorPane, FindMatch, HierarchyItemKind,
    HistoryRestoreScope, ProjectEffect, RestoreLocation, SpellingDictionaryScope, SpellingMenu,
    TreeClipboardKind, stable_id_string,
};

type RuntimeFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Executes effects against one exact project-session generation.
///
/// Clone this value into `Task::perform`. Every port call reacquires session
/// authorization, and every authored mutation is followed by a fresh query.
#[derive(Clone)]
pub(crate) struct NativeProjectEffectExecutor {
    ports: Arc<dyn RuntimeProjectPorts>,
    snapshot: Arc<ProjectSnapshot>,
    operation_sequence: Arc<AtomicU64>,
}

impl NativeProjectEffectExecutor {
    pub(crate) fn new(ports: ProjectUiPorts, snapshot: Arc<ProjectSnapshot>) -> Self {
        Self {
            ports: Arc::new(ProjectUiPortAdapter { ports }),
            snapshot,
            operation_sequence: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn refreshed(&self, snapshot: Arc<ProjectSnapshot>) -> Self {
        Self {
            ports: Arc::clone(&self.ports),
            snapshot,
            operation_sequence: Arc::clone(&self.operation_sequence),
        }
    }

    /// Executes one project effect and returns an owned Iced-task completion.
    pub(crate) async fn execute_project_effect(
        self,
        effect: ProjectEffect,
    ) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        #[cfg(feature = "diagnostics")]
        let effect_name = project_effect_name(&effect);
        #[cfg(feature = "diagnostics")]
        let started = diagnostics::enabled(DiagnosticLevel::Trace).then(Instant::now);
        #[cfg(feature = "diagnostics")]
        diagnostics::event!(
            DiagnosticLevel::Trace,
            "ui.project-effect",
            "started",
            &[
                ("effect", effect_name),
                (
                    "snapshot_revision",
                    &self.snapshot.project.revision.value().to_string()
                )
            ],
        );
        let result = self.execute_project_effect_inner(effect).await;
        #[cfg(feature = "diagnostics")]
        match &result {
            Ok(_) => diagnostics::event!(
                DiagnosticLevel::Trace,
                "ui.project-effect",
                "completed",
                &[("effect", effect_name)],
            ),
            Err(error) => diagnostics::event!(
                DiagnosticLevel::Error,
                "ui.project-effect",
                "failed",
                &[("effect", effect_name), ("error", &error.to_string())],
            ),
        }
        #[cfg(feature = "diagnostics")]
        if let Some(started) = started {
            diagnostics::timing(effect_name, "project-effect", started.elapsed());
        }
        result
    }

    async fn execute_project_effect_inner(
        self,
        effect: ProjectEffect,
    ) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        self.ports.authorize()?;

        if let Some(unsupported) = unsupported_project_effect(&effect) {
            return Err(ProjectRuntimeError::Unsupported(unsupported));
        }

        let current = self.current_snapshot().await?;
        let resolvers = StableIdResolvers::from_snapshot(&current);

        match effect {
            ProjectEffect::SetContinuityDecision { record, expected } => {
                let snapshot = self
                    .ports
                    .set_continuity_decision(*record, expected.map(|record| *record))
                    .await?;
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::ImportResearch {
                nonce,
                parent_id,
                title,
                question,
                answer,
                sources,
                form,
                retrieved_at,
            } => {
                let parent = resolvers.node(&parent_id)?;
                if current.project.nodes.section(parent)
                    != Some(parchmint_domain::ProjectSection::Research)
                    || (sources.is_empty() && form != crate::ResearchImportForm::Summary)
                    || (form == crate::ResearchImportForm::Original && sources.len() != 1)
                {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "Research destination or sources are unavailable",
                    ));
                }
                let request = CreateResearchDocumentWorkflow {
                    document: CreateDocumentWorkflow {
                        node: NodeId::from_bytes(research_import_id(nonce, 1)),
                        document: DocumentId::from_bytes(research_import_id(nonce, 2)),
                        parent,
                        index: current.project.nodes.children(parent).len(),
                        title,
                    },
                    body: research_html(&question, &answer, &sources, form, retrieved_at)?,
                };
                let snapshot = if form == crate::ResearchImportForm::Original {
                    self.ports
                        .fetch_research_original(parchmint_ui_api::FetchResearchOriginalWorkflow {
                            document: request.document,
                            source_id: parchmint_domain::ResearchSourceId::from_bytes(
                                research_import_id(nonce, 3),
                            ),
                            source_url: sources[0].url.clone(),
                            body: request.body,
                        })
                        .await?
                } else {
                    self.ports.create_research_document(request).await?
                };
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::OpenDocumentInPrimary(document_id) => {
                self.open_documents(&current, &resolvers, EditorPane::Primary, [document_id])
                    .await
            }
            ProjectEffect::NavigateAssistantPassage {
                source,
                mount_generation,
                interaction_generation,
            } => {
                let range = parse_assistant_anchor(&source)?;
                let document = resolvers.document(&source.document_id)?;
                let (load, snapshot) = self.load_document(&current, document).await?;
                Ok(ProjectEffectCompletion::NavigateAssistantPassage {
                    snapshot: Box::new(snapshot),
                    document: ResolvedDocumentMount {
                        pane: EditorPane::Primary,
                        load,
                    },
                    range,
                    source,
                    mount_generation,
                    interaction_generation,
                })
            }
            ProjectEffect::ReturnToWriting {
                document_id,
                session,
                revision,
                selection,
                scroll_y,
                mount_generation,
                interaction_generation,
            } => {
                let document = resolvers.document(&document_id)?;
                let (load, snapshot) = self.load_document(&current, document).await?;
                Ok(ProjectEffectCompletion::ReturnToWriting {
                    snapshot: Box::new(snapshot),
                    document: ResolvedDocumentMount {
                        pane: EditorPane::Primary,
                        load,
                    },
                    session,
                    revision,
                    selection,
                    scroll_y,
                    mount_generation,
                    interaction_generation,
                })
            }
            ProjectEffect::OpenDocumentInCompanion(document_id) => {
                self.open_documents(&current, &resolvers, EditorPane::Companion, [document_id])
                    .await
            }
            ProjectEffect::CreateDraft { .. } => {
                let operation = self.operation_sequence.fetch_add(1, Ordering::Relaxed);
                let parent = parchmint_domain::NodeId::unfiled_root();
                let title = (1..)
                    .map(|index| {
                        if index == 1 {
                            "Untitled".to_owned()
                        } else {
                            format!("Untitled {index}")
                        }
                    })
                    .find(|title| {
                        !current
                            .project
                            .nodes
                            .iter()
                            .any(|(_, node)| node.title == *title)
                    })
                    .expect("finite project has an available draft title");
                let snapshot = self
                    .ports
                    .create_document(CreateDocumentWorkflow {
                        node: generated_node_id(&current, operation),
                        document: generated_document_id(&current, operation),
                        parent,
                        index: current.project.nodes.children(parent).len(),
                        title,
                    })
                    .await?;
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::FileDraft {
                node_id,
                title,
                parent_id,
            } => {
                let parent = resolvers.node(&parent_id)?;
                if node_id.starts_with("scratch-") {
                    let operation = self.operation_sequence.fetch_add(1, Ordering::Relaxed);
                    let snapshot = self
                        .ports
                        .create_document(CreateDocumentWorkflow {
                            node: generated_node_id(&current, operation),
                            document: generated_document_id(&current, operation),
                            parent,
                            index: current.project.nodes.children(parent).len(),
                            title,
                        })
                        .await?;
                    return Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                        snapshot,
                    )));
                }
                let node = resolvers.node(&node_id)?;
                if current.project.nodes.section(node)
                    != Some(parchmint_domain::ProjectSection::Unfiled)
                    || current.project.nodes.section(parent)
                        == Some(parchmint_domain::ProjectSection::Unfiled)
                {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "draft destination is no longer available",
                    ));
                }
                self.execute_commands([
                    ProjectCommand::rename_node(node, title),
                    ProjectCommand::move_node(
                        node,
                        parent,
                        current.project.nodes.children(parent).len(),
                    ),
                ])
                .await
            }
            ProjectEffect::CreateHierarchy {
                parent_id,
                kind,
                title,
            } => {
                let parent = resolvers.node(&parent_id)?;
                let index = current.project.nodes.children(parent).len();
                let operation = self.operation_sequence.fetch_add(1, Ordering::Relaxed);
                let id = generated_node_id(&current, operation);
                let command = match kind {
                    HierarchyItemKind::Group => {
                        ProjectCommand::create_group(id, parent, index, title)
                    }
                    HierarchyItemKind::Document => {
                        let document = generated_document_id(&current, operation);
                        let snapshot = self
                            .ports
                            .create_document(CreateDocumentWorkflow {
                                node: id,
                                document,
                                parent,
                                index,
                                title,
                            })
                            .await?;
                        return Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                            snapshot,
                        )));
                    }
                };
                match self.execute_commands([command]).await? {
                    ProjectEffectCompletion::RefreshedSnapshot(snapshot) => {
                        Ok(ProjectEffectCompletion::WorkflowSnapshot(snapshot))
                    }
                    _ => Err(ProjectRuntimeError::InvalidEffect(
                        "creating hierarchy produced an unexpected completion",
                    )),
                }
            }
            ProjectEffect::DiscardDraft(node_id) => {
                let nodes = resolve_distinct_nodes(&resolvers, vec![node_id])?;
                let node = *nodes.first().ok_or(ProjectRuntimeError::InvalidEffect(
                    "draft is no longer available",
                ))?;
                if current.project.nodes.section(node)
                    != Some(parchmint_domain::ProjectSection::Unfiled)
                {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "only unfiled drafts can be discarded",
                    ));
                }
                // Recovery protects this draft until the explicit discard. It
                // does not need a pre-delete History checkpoint or tombstone.
                // Keep the ordinary mutation completion so the native lane
                // persists this deletion before reporting it as saved.
                self.execute_commands([ProjectCommand::delete_node(node)])
                    .await
            }
            ProjectEffect::DeleteHierarchy(node_ids) => {
                let nodes = resolve_distinct_nodes(&resolvers, node_ids)?;
                if nodes.is_empty() {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "delete hierarchy requires at least one node",
                    ));
                }
                let snapshot = self
                    .ports
                    .delete_subtrees(DeleteSubtreesWorkflow {
                        nodes,
                        deleted_at_unix_millis: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_err(|_| {
                                ProjectRuntimeError::InvalidEffect(
                                    "system time predates the Unix epoch",
                                )
                            })?
                            .as_millis()
                            .try_into()
                            .map_err(|_| {
                                ProjectRuntimeError::InvalidEffect(
                                    "system time exceeds the deletion timestamp range",
                                )
                            })?,
                    })
                    .await?;
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::MoveHierarchy {
                node_ids,
                destination,
            } => {
                let nodes = resolve_distinct_nodes(&resolvers, node_ids)?;
                if nodes.is_empty() {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "move hierarchy requires at least one node",
                    ));
                }
                if let DragDestination::EditorPane(pane) = destination {
                    let documents = nodes
                        .into_iter()
                        .map(|node| resolvers.document_for_node(node))
                        .collect::<Result<Vec<_>, _>>()?;
                    return self.open_documents_by_id(&current, pane, documents).await;
                }
                let commands = plan_moves(&current, &resolvers, nodes, destination)?;
                self.execute_commands(commands).await
            }
            ProjectEffect::UndoProject => self.undo_project().await,
            ProjectEffect::RedoProject => self.redo_project().await,
            ProjectEffect::CommitNodeTitle { node_id, title } => {
                let node = resolvers.node(&node_id)?;
                self.execute_commands([ProjectCommand::rename_node(node, title)])
                    .await
            }
            ProjectEffect::CommitSynopsis { node_id, synopsis } => {
                let node = resolvers.node(&node_id)?;
                self.execute_commands([ProjectCommand::set_synopsis(node, synopsis)])
                    .await
            }
            ProjectEffect::CommitMetadataValue {
                node_id,
                field_id,
                value,
            } => {
                let node = resolvers.node(&node_id)?;
                let field = resolvers.metadata_field(&field_id)?;
                self.execute_commands([ProjectCommand::set_metadata_value(
                    node,
                    field,
                    Some(value),
                )])
                .await
            }
            ProjectEffect::UpsertMetadataField(definition) => {
                self.execute_commands([ProjectCommand::upsert_metadata_field(definition)])
                    .await
            }
            ProjectEffect::ReorderMetadataField {
                field_id,
                target_index,
            } => {
                let field = resolvers.metadata_field(&field_id)?;
                self.execute_commands([ProjectCommand::move_metadata_field(field, target_index)])
                    .await
            }
            ProjectEffect::DeleteMetadataField(field_id) => {
                let field = resolvers.metadata_field(&field_id)?;
                self.execute_commands([ProjectCommand::delete_metadata_field(field)])
                    .await
            }
            ProjectEffect::LoadGlobalDictionary => {
                Ok(ProjectEffectCompletion::GlobalDictionaryWords(
                    self.ports.global_dictionary().await?,
                ))
            }
            ProjectEffect::UpdateGlobalDictionaryWord { word, add } => {
                self.ports.update_global_dictionary(word, add).await?;
                Ok(ProjectEffectCompletion::GlobalDictionaryWords(
                    self.ports.global_dictionary().await?,
                ))
            }
            ProjectEffect::UpdateDictionaryWord { word, add } => {
                self.execute_commands([if add {
                    ProjectCommand::add_dictionary_word(word)
                } else {
                    ProjectCommand::remove_dictionary_word(word)
                }])
                .await
            }
            ProjectEffect::UpsertStyle(definition) => {
                self.execute_commands([ProjectCommand::upsert_style(definition)])
                    .await
            }
            ProjectEffect::DeleteStyle(style_id) => {
                let style = resolvers.style(&style_id)?;
                self.execute_commands([ProjectCommand::delete_style(style)])
                    .await
            }
            ProjectEffect::RestoreDeletedSubtree { node_id, location } => {
                let node = resolvers.deleted_node(&node_id)?;
                validate_restore_location(&current, &resolvers, node, &location)?;
                let snapshot = self.ports.restore_deleted_subtree(node).await?;
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::LoadCommentDocuments(documents) => {
                for document in documents {
                    let document = resolvers.document(&document)?;
                    if !current
                        .documents
                        .iter()
                        .any(|loaded| loaded.document_id == document)
                    {
                        self.ports.load_document(document).await?;
                    }
                }
                Ok(ProjectEffectCompletion::LoadedCommentDocuments(Box::new(
                    self.ports.snapshot().await?,
                )))
            }
            ProjectEffect::ApplyAppearanceToAllWindows(mode) => {
                let theme = self.ports.set_appearance(mode).await?;
                Ok(ProjectEffectCompletion::ApplyAppearance(theme))
            }
            ProjectEffect::SetProjectExportSettings(settings) => {
                self.execute_commands([ProjectCommand::set_project_export_settings(settings)])
                    .await
            }
            ProjectEffect::SaveThroughRevision(requested) => {
                let written = self.ports.save(ProjectSaveKind::Explicit).await?;
                if written < requested {
                    return Err(ProjectRuntimeError::SaveDidNotReach { requested, written });
                }
                Ok(ProjectEffectCompletion::SavedThrough(written))
            }
            ProjectEffect::FocusRecoveredEditor => {
                Ok(ProjectEffectCompletion::FocusRecoveredEditor)
            }
            ProjectEffect::NavigateSearchResult {
                match_id,
                revalidate_revision,
            } => {
                let (document_id, range, indexed_revision) = parse_search_match_id(&match_id)?;
                let document = resolvers.document(&document_id)?;
                let (load, snapshot) = self.load_document(&current, document).await?;
                if revalidate_revision && load.revision.value() != indexed_revision {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "search result no longer matches the current document revision",
                    ));
                }
                Ok(ProjectEffectCompletion::NavigateSearch {
                    snapshot: Box::new(snapshot),
                    document: ResolvedDocumentMount {
                        pane: EditorPane::Primary,
                        load,
                    },
                    range,
                })
            }
            ProjectEffect::CreateNamedSnapshot(name) => {
                let snapshot = self.ports.create_named_snapshot(name).await?;
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::RestoreHistory {
                checkpoint_id,
                scope,
            } => {
                let checkpoint = parchmint_domain::CheckpointId::from_bytes(parse_stable_hex(
                    &checkpoint_id,
                    "History checkpoint",
                )?);
                let snapshot = match scope {
                    HistoryRestoreScope::EntireProject => {
                        self.ports.restore_checkpoint(checkpoint).await?
                    }
                    HistoryRestoreScope::Document { document_id } => {
                        let document = DocumentId::from_bytes(parse_stable_hex(
                            &document_id,
                            "History document",
                        )?);
                        self.ports
                            .restore_document_checkpoint(checkpoint, document)
                            .await?
                    }
                };
                Ok(ProjectEffectCompletion::WorkflowSnapshot(Box::new(
                    snapshot,
                )))
            }
            ProjectEffect::PasteCopiedSubtrees {
                node_ids,
                destination,
            } => {
                if node_ids.is_empty() {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "copy paste requires at least one subtree root",
                    ));
                }
                let sources = resolve_distinct_nodes(&resolvers, node_ids)?;
                let (parent, index) = paste_location(&current, &resolvers, &destination)?;
                let snapshot = self
                    .ports
                    .duplicate_subtrees(DuplicateSubtreesWorkflow {
                        sources,
                        parent,
                        index,
                    })
                    .await?;
                Ok(ProjectEffectCompletion::TreePaste {
                    snapshot: Box::new(snapshot.snapshot),
                    kind: TreeClipboardKind::Copy,
                    created_roots: snapshot
                        .created_roots
                        .iter()
                        .map(|node| stable_id_string(node.as_bytes()))
                        .collect(),
                })
            }
            ProjectEffect::PasteCutSubtrees {
                node_ids,
                destination,
            } => {
                let nodes = resolve_distinct_nodes(&resolvers, node_ids)?;
                if nodes.is_empty() {
                    return Err(ProjectRuntimeError::InvalidEffect(
                        "cut paste requires at least one subtree root",
                    ));
                }
                let commands = plan_moves(&current, &resolvers, nodes, destination)?;
                let moves = commands
                    .into_iter()
                    .map(|command| match command {
                        ProjectCommand::MoveNode { id, parent, index } => MoveNodeWorkflow {
                            node: id,
                            parent,
                            index,
                        },
                        _ => unreachable!("move planner returns only MoveNode commands"),
                    })
                    .collect();
                let snapshot = self.ports.move_nodes(MoveNodesWorkflow { moves }).await?;
                Ok(ProjectEffectCompletion::TreePaste {
                    snapshot: Box::new(snapshot),
                    kind: TreeClipboardKind::Cut,
                    created_roots: Vec::new(),
                })
            }
            ProjectEffect::SearchProject { .. }
            | ProjectEffect::PreviewHistory(_)
            | ProjectEffect::PreviewDeleted { .. }
            | ProjectEffect::BuildReplacementPreview { .. }
            | ProjectEffect::ApplyGlobalReplacement { .. }
            | ProjectEffect::ExportEntireManuscript { .. }
            | ProjectEffect::ChooseExportDestination
            | ProjectEffect::CancelExport
            | ProjectEffect::OpenExportResult(_)
            | ProjectEffect::RevealExportResult(_)
            | ProjectEffect::ReconcileRecovery
            | ProjectEffect::DiscardRecovery
            | ProjectEffect::ReinitializeHistory => {
                unreachable!("unsupported project effects return before snapshot resolution")
            }
        }
    }

    /// Resolves or executes one editor effect without retaining framework handles.
    pub(crate) async fn execute_editor_effect(
        self,
        effect: EditorEffect,
    ) -> Result<EditorEffectCompletion, ProjectRuntimeError> {
        #[cfg(feature = "diagnostics")]
        let effect_name = editor_effect_name(&effect);
        #[cfg(feature = "diagnostics")]
        let started = diagnostics::enabled(DiagnosticLevel::Trace).then(Instant::now);
        #[cfg(feature = "diagnostics")]
        diagnostics::event!(
            DiagnosticLevel::Trace,
            "ui.editor-effect",
            "started",
            &[("effect", effect_name)],
        );
        let result = self.execute_editor_effect_inner(effect).await;
        #[cfg(feature = "diagnostics")]
        match &result {
            Ok(_) => diagnostics::event!(
                DiagnosticLevel::Trace,
                "ui.editor-effect",
                "completed",
                &[("effect", effect_name)],
            ),
            Err(error) => diagnostics::event!(
                DiagnosticLevel::Error,
                "ui.editor-effect",
                "failed",
                &[("effect", effect_name), ("error", &error.to_string())],
            ),
        }
        #[cfg(feature = "diagnostics")]
        if let Some(started) = started {
            diagnostics::timing(effect_name, "editor-effect", started.elapsed());
        }
        result
    }

    async fn execute_editor_effect_inner(
        self,
        effect: EditorEffect,
    ) -> Result<EditorEffectCompletion, ProjectRuntimeError> {
        self.ports.authorize()?;

        match effect {
            EditorEffect::RequestSave => {
                let written = self.ports.save(ProjectSaveKind::Explicit).await?;
                Ok(EditorEffectCompletion::SavedThrough(written))
            }
            EditorEffect::MountDocument {
                pane,
                view,
                document_id,
            } => {
                let current = self.current_snapshot().await?;
                let resolvers = StableIdResolvers::from_snapshot(&current);
                let document = resolvers.document(&document_id)?;
                let (load, snapshot) = self.load_document(&current, document).await?;
                Ok(EditorEffectCompletion::Intent(EditorRuntimeIntent::Mount {
                    pane,
                    view,
                    load,
                    snapshot: Box::new(snapshot),
                }))
            }
            EditorEffect::UnmountView { pane, view } => Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::Unmount { pane, view },
            )),
            EditorEffect::SetSearchDecorations {
                view,
                matches,
                active,
            } => {
                let decorations = matches
                    .into_iter()
                    .map(|range| {
                        AdapterSearchDecoration::new(selection(range.start(), range.end()))
                    })
                    .collect();
                let active = active.map(|range| {
                    AdapterSearchDecoration::new(selection(range.start(), range.end()))
                });
                Ok(EditorEffectCompletion::Intent(
                    EditorRuntimeIntent::SetSearchDecorations {
                        view,
                        decorations,
                        active,
                    },
                ))
            }
            EditorEffect::SetSpellcheckDecorations { view, decorations } => {
                let decorations = decorations
                    .into_iter()
                    .map(|decoration| {
                        let range = decoration.range();
                        AdapterSpellDecoration::new(selection(range.start(), range.end()))
                    })
                    .collect();
                Ok(EditorEffectCompletion::Intent(
                    EditorRuntimeIntent::SetSpellcheckDecorations { view, decorations },
                ))
            }
            EditorEffect::ShowSpellingMenu(menu) => Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::ShowSpellingMenu(menu),
            )),
            EditorEffect::SpellingDictionaryAction {
                word, scope, add, ..
            } => match scope {
                SpellingDictionaryScope::Project => {
                    let command = if add {
                        ProjectCommand::add_dictionary_word(word)
                    } else {
                        ProjectCommand::remove_dictionary_word(word)
                    };
                    self.execute_commands([command])
                        .await
                        .map(EditorEffectCompletion::ProjectMutation)
                }
                SpellingDictionaryScope::Global => {
                    self.ports.update_global_dictionary(word, add).await?;
                    Ok(EditorEffectCompletion::GlobalDictionaryUpdated)
                }
            },
            EditorEffect::RestoreEditorFocus { view } => Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::RestoreFocus { view },
            )),
            EditorEffect::Command { view, command } => Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::Command { view, command },
            )),
            EditorEffect::NavigateCommentAnchor {
                view,
                comment_id,
                highlight,
            } => Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::NavigateCommentAnchor {
                    view,
                    comment: CommentId::from_bytes(parse_stable_hex(&comment_id, "comment")?),
                    highlight,
                },
            )),
            // The reducer already presents the orphaned thread. It has no live
            // text location to navigate and need not query persisted comments.
            EditorEffect::ShowOrphanedComment { .. } => Ok(EditorEffectCompletion::Noop),
        }
    }

    async fn current_snapshot(&self) -> Result<ProjectSnapshot, ProjectRuntimeError> {
        let current = self.ports.snapshot().await?;
        // Project commands depend on the outline revision. Recovery and document
        // hydration can advance document state independently, so resolve document
        // operations from this fresh snapshot and validate their own inputs.
        if self.snapshot.project.revision != current.project.revision {
            return Err(ProjectRuntimeError::StaleSnapshot {
                expected: self.snapshot.project.revision,
                actual: current.project.revision,
            });
        }
        Ok(current)
    }

    async fn load_document(
        &self,
        snapshot: &ProjectSnapshot,
        document: DocumentId,
    ) -> Result<(CanonicalDocumentLoad, ProjectSnapshot), ProjectRuntimeError> {
        if snapshot
            .documents
            .iter()
            .any(|candidate| candidate.document_id == document)
        {
            return Ok((canonical_load(snapshot, document)?, snapshot.clone()));
        }
        self.ports.load_document(document).await?;
        let refreshed = self.ports.snapshot().await?;
        let load = canonical_load(&refreshed, document)?;
        Ok((load, refreshed))
    }

    async fn execute_commands(
        &self,
        commands: impl IntoIterator<Item = ProjectCommand>,
    ) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        let commands = commands.into_iter().collect::<Vec<_>>();
        if commands.is_empty() {
            return Ok(ProjectEffectCompletion::Unchanged);
        }
        let mut simulated = self.snapshot.project.clone();
        for command in &commands {
            simulated = apply_project_command(&simulated, simulated.revision, command.clone())
                .map_err(|error| ProjectRuntimeError::Port {
                    service: "apply_project_command preflight",
                    message: error.to_string(),
                })?
                .project;
        }
        // Re-submitting an unchanged title, synopsis, setting, or style must
        // not allocate an undo entry, advance revisions, or request a save.
        simulated.revision = self.snapshot.project.revision;
        if simulated == self.snapshot.project {
            return Ok(ProjectEffectCompletion::Unchanged);
        }
        for command in commands {
            self.ports.execute(command).await?;
        }
        let snapshot = self.ports.snapshot().await?;
        Ok(ProjectEffectCompletion::RefreshedSnapshot(Box::new(
            snapshot,
        )))
    }

    async fn undo_project(&self) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        self.ports.undo().await?;
        let snapshot = self.ports.snapshot().await?;
        Ok(ProjectEffectCompletion::RefreshedSnapshot(Box::new(
            snapshot,
        )))
    }

    async fn redo_project(&self) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        self.ports.redo().await?;
        let snapshot = self.ports.snapshot().await?;
        Ok(ProjectEffectCompletion::RefreshedSnapshot(Box::new(
            snapshot,
        )))
    }

    async fn open_documents(
        &self,
        snapshot: &ProjectSnapshot,
        resolvers: &StableIdResolvers,
        pane: EditorPane,
        document_ids: impl IntoIterator<Item = String>,
    ) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        let documents = document_ids
            .into_iter()
            .map(|id| resolvers.document(&id))
            .collect::<Result<Vec<_>, _>>()?;
        self.open_documents_by_id(snapshot, pane, documents).await
    }

    async fn open_documents_by_id(
        &self,
        snapshot: &ProjectSnapshot,
        pane: EditorPane,
        documents: impl IntoIterator<Item = DocumentId>,
    ) -> Result<ProjectEffectCompletion, ProjectRuntimeError> {
        let mut snapshot = snapshot.clone();
        let mut mounts = Vec::new();
        for document in documents {
            let (load, refreshed) = self.load_document(&snapshot, document).await?;
            snapshot = refreshed;
            mounts.push(ResolvedDocumentMount { pane, load });
        }
        Ok(ProjectEffectCompletion::OpenDocuments {
            snapshot: Box::new(snapshot),
            documents: mounts,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProjectEffectCompletion {
    Unchanged,
    LoadedCommentDocuments(Box<ProjectSnapshot>),
    RefreshedSnapshot(Box<ProjectSnapshot>),
    WorkflowSnapshot(Box<ProjectSnapshot>),
    AdoptedSnapshot(Box<ProjectSnapshot>),
    TreePaste {
        snapshot: Box<ProjectSnapshot>,
        kind: TreeClipboardKind,
        created_roots: Vec<String>,
    },
    OpenDocuments {
        snapshot: Box<ProjectSnapshot>,
        documents: Vec<ResolvedDocumentMount>,
    },
    ApplyAppearance(ThemeSnapshot),
    GlobalDictionaryWords(Vec<String>),
    SavedThrough(u64),
    FocusRecoveredEditor,
    NavigateSearch {
        snapshot: Box<ProjectSnapshot>,
        document: ResolvedDocumentMount,
        range: FindMatch,
    },
    NavigateAssistantPassage {
        snapshot: Box<ProjectSnapshot>,
        document: ResolvedDocumentMount,
        range: FindMatch,
        source: Box<parchmint_assistant_api::ContextPassage>,
        mount_generation: u64,
        interaction_generation: u64,
    },
    ReturnToWriting {
        snapshot: Box<ProjectSnapshot>,
        document: ResolvedDocumentMount,
        session: parchmint_editor_api::SharedEditorSession,
        revision: parchmint_editor_api::EditorRevision,
        selection: EditorSelection,
        scroll_y: f32,
        mount_generation: u64,
        interaction_generation: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedDocumentMount {
    pub(crate) pane: EditorPane,
    pub(crate) load: CanonicalDocumentLoad,
}

#[derive(Debug, Clone, PartialEq)]
struct DuplicateWorkflowResult {
    snapshot: ProjectSnapshot,
    created_roots: Vec<NodeId>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EditorEffectCompletion {
    Intent(EditorRuntimeIntent),
    ProjectMutation(ProjectEffectCompletion),
    GlobalDictionaryUpdated,
    Noop,
    SavedThrough(u64),
}

/// Typed intent requiring the native mounted-editor registry or native UI.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EditorRuntimeIntent {
    Command {
        view: ViewId,
        command: EditorCommand,
    },
    Mount {
        pane: EditorPane,
        view: ViewId,
        load: CanonicalDocumentLoad,
        snapshot: Box<ProjectSnapshot>,
    },
    Unmount {
        pane: EditorPane,
        view: ViewId,
    },
    SetSearchDecorations {
        view: ViewId,
        decorations: Vec<AdapterSearchDecoration>,
        active: Option<AdapterSearchDecoration>,
    },
    SetSpellcheckDecorations {
        view: ViewId,
        decorations: Vec<AdapterSpellDecoration>,
    },
    NavigateCommentAnchor {
        view: ViewId,
        comment: CommentId,
        highlight: bool,
    },
    ShowSpellingMenu(SpellingMenu),
    RestoreFocus {
        view: ViewId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StableIdKind {
    Node,
    DeletedNode,
    Document,
    MetadataField,
    Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnsupportedCategory {
    Search,
    Replacement,
    Export,
    ExternalOpen,
    History,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnsupportedEffect {
    pub(crate) category: UnsupportedCategory,
    pub(crate) missing_boundary: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProjectRuntimeError {
    StaleSession {
        session_id: u64,
        generation: u64,
    },
    StaleSnapshot {
        expected: ProjectRevision,
        actual: ProjectRevision,
    },
    UnknownStableId {
        kind: StableIdKind,
        ui_id: String,
    },
    InvalidEffect(&'static str),
    ResearchNotStarted(String),
    Port {
        service: &'static str,
        message: String,
    },
    SaveDidNotReach {
        requested: u64,
        written: u64,
    },
    Unsupported(UnsupportedEffect),
}

impl ProjectRuntimeError {
    pub(crate) fn user_message(&self) -> String {
        match self {
            Self::Port { message, .. } => format!("The action could not complete: {message}"),
            Self::ResearchNotStarted(message) => message.clone(),
            Self::StaleSession { .. } => "This project is no longer open.".to_owned(),
            Self::StaleSnapshot { .. } => "The project changed. Please try again.".to_owned(),
            Self::UnknownStableId { .. } => "This item is no longer available.".to_owned(),
            Self::SaveDidNotReach { .. } => {
                "Some changes could not be saved. Please try saving again.".to_owned()
            }
            Self::InvalidEffect(_) | Self::Unsupported(_) => {
                "This action is unavailable in the current view.".to_owned()
            }
        }
    }
}

impl fmt::Display for ProjectRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleSession {
                session_id,
                generation,
            } => write!(
                formatter,
                "project session {session_id} generation {generation} is no longer current"
            ),
            Self::StaleSnapshot { expected, actual } => write!(
                formatter,
                "project snapshot changed before the effect ran: expected revision {}, actual {}",
                expected.value(),
                actual.value()
            ),
            Self::UnknownStableId { kind, ui_id } => {
                write!(formatter, "unknown {kind:?} UI ID {ui_id}")
            }
            Self::InvalidEffect(reason) => write!(formatter, "invalid project effect: {reason}"),
            Self::ResearchNotStarted(message) => {
                write!(formatter, "research import was not started: {message}")
            }
            Self::Port { service, message } => write!(formatter, "{service} failed: {message}"),
            Self::SaveDidNotReach { requested, written } => write!(
                formatter,
                "save wrote through revision {written}, below requested revision {requested}"
            ),
            Self::Unsupported(unsupported) => write!(
                formatter,
                "unsupported {:?} effect: missing {}",
                unsupported.category, unsupported.missing_boundary
            ),
        }
    }
}

#[cfg(feature = "diagnostics")]
fn project_effect_name(effect: &ProjectEffect) -> &'static str {
    match effect {
        ProjectEffect::SetContinuityDecision { .. } => "set-continuity-decision",
        ProjectEffect::ImportResearch { .. } => "import-research",
        ProjectEffect::OpenDocumentInPrimary(_) => "open-document-primary",
        ProjectEffect::NavigateAssistantPassage { .. } => "navigate-assistant-passage",
        ProjectEffect::ReturnToWriting { .. } => "return-to-writing",
        ProjectEffect::OpenDocumentInCompanion(_) => "open-document-companion",
        ProjectEffect::CreateHierarchy { .. } => "create-hierarchy",
        ProjectEffect::CreateDraft { .. } => "create-draft",
        ProjectEffect::FileDraft { .. } => "file-draft",
        ProjectEffect::DeleteHierarchy(_) => "delete-hierarchy",
        ProjectEffect::DiscardDraft(_) => "discard-draft",
        ProjectEffect::MoveHierarchy { .. } => "move-hierarchy",
        ProjectEffect::PasteCopiedSubtrees { .. } => "paste-copied-subtrees",
        ProjectEffect::PasteCutSubtrees { .. } => "paste-cut-subtrees",
        ProjectEffect::UndoProject => "undo-project",
        ProjectEffect::RedoProject => "redo-project",
        ProjectEffect::CommitNodeTitle { .. } => "commit-node-title",
        ProjectEffect::CommitSynopsis { .. } => "commit-synopsis",
        ProjectEffect::CommitMetadataValue { .. } => "commit-metadata-value",
        ProjectEffect::UpsertMetadataField(_) => "upsert-metadata-field",
        ProjectEffect::ReorderMetadataField { .. } => "reorder-metadata-field",
        ProjectEffect::DeleteMetadataField(_) => "delete-metadata-field",
        ProjectEffect::UpsertStyle(_) => "upsert-style",
        ProjectEffect::UpdateDictionaryWord { .. }
        | ProjectEffect::UpdateGlobalDictionaryWord { .. } => "update-dictionary",
        ProjectEffect::LoadGlobalDictionary => "load-global-dictionary",
        ProjectEffect::DeleteStyle(_) => "delete-style",
        ProjectEffect::SearchProject { .. } => "search-project",
        ProjectEffect::NavigateSearchResult { .. } => "navigate-search-result",
        ProjectEffect::BuildReplacementPreview { .. } => "build-replacement-preview",
        ProjectEffect::ApplyGlobalReplacement { .. } => "apply-global-replacement",
        ProjectEffect::CreateNamedSnapshot(_) => "create-named-snapshot",
        ProjectEffect::PreviewHistory(_) => "preview-history",
        ProjectEffect::PreviewDeleted { .. } => "preview-deleted",
        ProjectEffect::RestoreHistory { .. } => "restore-history",
        ProjectEffect::ReinitializeHistory => "reinitialize-history",
        ProjectEffect::RestoreDeletedSubtree { .. } => "restore-deleted-subtree",
        ProjectEffect::ApplyAppearanceToAllWindows(_) => "apply-appearance",
        ProjectEffect::SetProjectExportSettings(_) => "set-export-settings",
        ProjectEffect::ExportEntireManuscript { .. } => "export-entire-manuscript",
        ProjectEffect::ChooseExportDestination => "choose-export-destination",
        ProjectEffect::CancelExport => "cancel-export",
        ProjectEffect::OpenExportResult(_) => "open-export-result",
        ProjectEffect::RevealExportResult(_) => "reveal-export-result",
        ProjectEffect::SaveThroughRevision(_) => "save-through-revision",
        ProjectEffect::FocusRecoveredEditor => "focus-recovered-editor",
        ProjectEffect::LoadCommentDocuments(_) => "load-group-comments",
        ProjectEffect::ReconcileRecovery => "reconcile-recovery",
        ProjectEffect::DiscardRecovery => "discard-recovery",
    }
}

#[cfg(feature = "diagnostics")]
fn editor_effect_name(effect: &EditorEffect) -> &'static str {
    match effect {
        EditorEffect::Command { .. } => "command",
        EditorEffect::MountDocument { .. } => "mount-document",
        EditorEffect::UnmountView { .. } => "unmount-view",
        EditorEffect::SetSearchDecorations { .. } => "set-search-decorations",
        EditorEffect::SetSpellcheckDecorations { .. } => "set-spellcheck-decorations",
        EditorEffect::NavigateCommentAnchor { .. } => "navigate-comment-anchor",
        EditorEffect::ShowOrphanedComment { .. } => "show-orphaned-comment",
        EditorEffect::ShowSpellingMenu(_) => "show-spelling-menu",
        EditorEffect::SpellingDictionaryAction { .. } => "spelling-dictionary-action",
        EditorEffect::RestoreEditorFocus { .. } => "restore-editor-focus",
        EditorEffect::RequestSave => "request-save",
    }
}

impl Error for ProjectRuntimeError {}

#[derive(Debug)]
enum PortError {
    Stale {
        session_id: u64,
        generation: u64,
    },
    Failed {
        service: &'static str,
        message: String,
    },
    ResearchNotStarted(String),
}

impl From<PortError> for ProjectRuntimeError {
    fn from(error: PortError) -> Self {
        match error {
            PortError::Stale {
                session_id,
                generation,
            } => Self::StaleSession {
                session_id,
                generation,
            },
            PortError::Failed { service, message } => Self::Port { service, message },
            PortError::ResearchNotStarted(message) => Self::ResearchNotStarted(message),
        }
    }
}

trait RuntimeProjectPorts: Send + Sync {
    fn authorize(&self) -> Result<(), PortError>;
    fn snapshot(&self) -> RuntimeFuture<Result<ProjectSnapshot, PortError>>;
    fn load_document(
        &self,
        document: DocumentId,
    ) -> RuntimeFuture<Result<parchmint_application::DocumentSnapshot, PortError>>;
    fn execute(&self, command: ProjectCommand) -> RuntimeFuture<Result<(), PortError>>;
    fn undo(&self) -> RuntimeFuture<Result<(), PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectCommandDispatcher::undo",
                message: "project undo is unavailable for this session".to_owned(),
            })
        })
    }
    fn redo(&self) -> RuntimeFuture<Result<(), PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectCommandDispatcher::redo",
                message: "project redo is unavailable for this session".to_owned(),
            })
        })
    }
    fn save(&self, kind: ProjectSaveKind) -> RuntimeFuture<Result<u64, PortError>>;
    fn set_appearance(
        &self,
        mode: AppearanceMode,
    ) -> RuntimeFuture<Result<ThemeSnapshot, PortError>>;
    fn global_dictionary(&self) -> RuntimeFuture<Result<Vec<String>, PortError>>;
    fn update_global_dictionary(
        &self,
        word: String,
        add: bool,
    ) -> RuntimeFuture<Result<(), PortError>>;
    fn create_document(
        &self,
        _request: CreateDocumentWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::create_document",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
    fn set_continuity_decision(
        &self,
        _record: parchmint_domain::ContinuityDecisionRecord,
        _expected: Option<parchmint_domain::ContinuityDecisionRecord>,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::set_continuity_decision",
                message: "Continuity decisions are unavailable".to_owned(),
            })
        })
    }
    fn create_research_document(
        &self,
        _request: CreateResearchDocumentWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::create_research_document",
                message: "Research import is unavailable".to_owned(),
            })
        })
    }
    fn fetch_research_original(
        &self,
        _request: parchmint_ui_api::FetchResearchOriginalWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::fetch_research_original",
                message: "Original-source import is unavailable".into(),
            })
        })
    }
    fn move_nodes(
        &self,
        _request: MoveNodesWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::move_nodes",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
    fn delete_subtrees(
        &self,
        _request: DeleteSubtreesWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::delete_subtrees",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
    fn restore_deleted_subtree(
        &self,
        _node: NodeId,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::restore_deleted_subtree",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
    fn duplicate_subtrees(
        &self,
        _request: DuplicateSubtreesWorkflow,
    ) -> RuntimeFuture<Result<DuplicateWorkflowResult, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::duplicate_subtrees",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
    fn create_named_snapshot(
        &self,
        _name: String,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::create_named_snapshot",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
    fn restore_checkpoint(
        &self,
        _checkpoint: parchmint_domain::CheckpointId,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::restore_checkpoint",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }

    fn restore_document_checkpoint(
        &self,
        _checkpoint: parchmint_domain::CheckpointId,
        _document: DocumentId,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        Box::pin(async {
            Err(PortError::Failed {
                service: "ProjectWorkflowPort::restore_document_checkpoint",
                message: "workflow port is unavailable".to_owned(),
            })
        })
    }
}

impl From<parchmint_ui_api::StaleProjectSession> for PortError {
    fn from(error: parchmint_ui_api::StaleProjectSession) -> Self {
        Self::Stale {
            session_id: error.session().session_id(),
            generation: error.session().generation(),
        }
    }
}

struct ProjectUiPortAdapter {
    ports: ProjectUiPorts,
}

fn flush_research_import_draft(ports: &ProjectUiPorts) -> Result<(), PortError> {
    let access = ports.access().map_err(PortError::from)?;
    access
        .assistant(|assistant| assistant.map(|service| service.flush_conversation()))
        .map_err(PortError::from)?
        .ok_or_else(|| {
            PortError::ResearchNotStarted("Research draft storage is unavailable.".into())
        })?
        .map_err(PortError::ResearchNotStarted)
}

impl RuntimeProjectPorts for ProjectUiPortAdapter {
    fn fetch_research_original(
        &self,
        request: parchmint_ui_api::FetchResearchOriginalWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let (sender, receiver) = iced::futures::channel::oneshot::channel();
            crate::native::worker_pool::submit_research_source(move || {
                let result = (|| {
                    flush_research_import_draft(&ports)?;
                    let access = ports.access().map_err(PortError::from)?;
                    access
                        .workflows(|workflows| workflows.fetch_research_original(request))
                        .map_err(PortError::from)?
                        .map(|result| result.snapshot)
                        .map_err(|error| {
                            if error.is_not_started() {
                                PortError::ResearchNotStarted(error.to_string())
                            } else {
                                PortError::Failed {
                                    service: "ProjectWorkflowPort::fetch_research_original",
                                    message: error.to_string(),
                                }
                            }
                        })
                })();
                let _ = sender.send(result);
            })
            .map_err(PortError::ResearchNotStarted)?;
            receiver.await.map_err(|_| PortError::Failed {
                service: "research download",
                message: "The download worker stopped.".into(),
            })?
        })
    }
    fn create_research_document(
        &self,
        request: CreateResearchDocumentWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let (sender, receiver) = iced::futures::channel::oneshot::channel();
            crate::native::worker_pool::submit_research_source(move || {
                let result = (|| {
                    flush_research_import_draft(&ports)?;
                    let access = ports.access().map_err(PortError::from)?;
                    access
                        .workflows(|workflows| workflows.create_research_document(request))
                        .map_err(PortError::from)?
                        .map(|result| result.snapshot)
                        .map_err(|error| PortError::Failed {
                            service: "ProjectWorkflowPort::create_research_document",
                            message: error.to_string(),
                        })
                })();
                let _ = sender.send(result);
            })
            .map_err(PortError::ResearchNotStarted)?;
            receiver.await.map_err(|_| PortError::Failed {
                service: "research save",
                message: "The save worker stopped.".into(),
            })?
        })
    }
    fn authorize(&self) -> Result<(), PortError> {
        self.ports.access().map(|_| ()).map_err(PortError::from)
    }

    fn snapshot(&self) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .snapshot(|query| query.snapshot())
                .map_err(PortError::from)?
                .map_err(|error| PortError::Failed {
                    service: "ProjectSnapshotQuery::snapshot",
                    message: error.to_string(),
                })
        })
    }

    fn load_document(
        &self,
        document: DocumentId,
    ) -> RuntimeFuture<Result<parchmint_application::DocumentSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .snapshot(|query| query.load_document(document))
                .map_err(PortError::from)?
                .map_err(|error| PortError::Failed {
                    service: "ProjectSnapshotQuery::load_document",
                    message: error.to_string(),
                })
        })
    }

    fn execute(&self, command: ProjectCommand) -> RuntimeFuture<Result<(), PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .commands_service()
                .map_err(PortError::from)?
                .execute(command)
                .await
                .map(|_| ())
                .map_err(application_error)
        })
    }

    fn undo(&self) -> RuntimeFuture<Result<(), PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .commands_service()
                .map_err(PortError::from)?
                .undo()
                .await
                .map(|_| ())
                .map_err(application_error)
        })
    }

    fn redo(&self) -> RuntimeFuture<Result<(), PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .commands_service()
                .map_err(PortError::from)?
                .redo()
                .await
                .map(|_| ())
                .map_err(application_error)
        })
    }

    fn save(&self, kind: ProjectSaveKind) -> RuntimeFuture<Result<u64, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let handle = {
                let access = ports.access().map_err(PortError::from)?;
                let (handle, _) = access
                    .persistence(|persistence| persistence.request_save(kind))
                    .map_err(PortError::from)?
                    .map_err(|error| PortError::Failed {
                        service: "ProjectPersistencePort::request_save",
                        message: error.to_string(),
                    })?;
                handle
            };
            let access = ports.access().map_err(PortError::from)?;
            let saved = access
                .persistence(|persistence| persistence.await_save(handle))
                .map_err(PortError::from)?
                .map_err(|error| PortError::Failed {
                    service: "ProjectPersistencePort::await_save",
                    message: error.to_string(),
                })?;
            Ok(saved.written.project_revision.value())
        })
    }

    fn set_appearance(
        &self,
        mode: AppearanceMode,
    ) -> RuntimeFuture<Result<ThemeSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let preferences = {
                let access = ports.access().map_err(PortError::from)?;
                access
                    .preferences_service()
                    .map_err(PortError::from)?
                    .load()
                    .await
                    .map_err(|error| PortError::Failed {
                        service: "PreferenceService::load",
                        message: error.to_string(),
                    })?
            };
            let access = ports.access().map_err(PortError::from)?;
            access
                .appearance_service()
                .map_err(PortError::from)?
                .set_mode(preferences.revision, mode)
                .await
                .map_err(|error| PortError::Failed {
                    service: "AppearanceService::set_mode",
                    message: error.to_string(),
                })
        })
    }

    fn global_dictionary(&self) -> RuntimeFuture<Result<Vec<String>, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .preferences_service()
                .map_err(PortError::from)?
                .load()
                .await
                .map(|snapshot| snapshot.values.global_dictionary)
                .map_err(|error| PortError::Failed {
                    service: "PreferenceService::load",
                    message: error.to_string(),
                })
        })
    }

    fn update_global_dictionary(
        &self,
        word: String,
        add: bool,
    ) -> RuntimeFuture<Result<(), PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let preferences = {
                let access = ports.access().map_err(PortError::from)?;
                access
                    .preferences_service()
                    .map_err(PortError::from)?
                    .load()
                    .await
                    .map_err(|error| PortError::Failed {
                        service: "PreferenceService::load",
                        message: error.to_string(),
                    })?
            };
            let command = if add {
                PreferenceCommand::AddGlobalDictionaryWord(word)
            } else {
                PreferenceCommand::RemoveGlobalDictionaryWord(word)
            };
            let access = ports.access().map_err(PortError::from)?;
            access
                .preferences_service()
                .map_err(PortError::from)?
                .update(preferences.revision, command)
                .await
                .map(|_| ())
                .map_err(|error| PortError::Failed {
                    service: "PreferenceService::update",
                    message: error.to_string(),
                })
        })
    }

    fn set_continuity_decision(
        &self,
        record: parchmint_domain::ContinuityDecisionRecord,
        expected: Option<parchmint_domain::ContinuityDecisionRecord>,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.set_continuity_decision(record, expected))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::set_continuity_decision",
                    message: error.to_string(),
                })
        })
    }

    fn create_document(
        &self,
        request: CreateDocumentWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.create_document(request))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::create_document",
                    message: error.to_string(),
                })
        })
    }

    fn move_nodes(
        &self,
        request: MoveNodesWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.move_nodes(request))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::move_nodes",
                    message: error.to_string(),
                })
        })
    }

    fn delete_subtrees(
        &self,
        request: DeleteSubtreesWorkflow,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.delete_subtrees(request))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::delete_subtrees",
                    message: error.to_string(),
                })
        })
    }

    fn restore_deleted_subtree(
        &self,
        node: NodeId,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.restore_deleted_subtree(node))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::restore_deleted_subtree",
                    message: error.to_string(),
                })
        })
    }

    fn duplicate_subtrees(
        &self,
        request: DuplicateSubtreesWorkflow,
    ) -> RuntimeFuture<Result<DuplicateWorkflowResult, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.duplicate_subtrees(request))
                .map_err(PortError::from)?
                .map(|result| DuplicateWorkflowResult {
                    snapshot: result.workflow.snapshot,
                    created_roots: result.created_roots,
                })
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::duplicate_subtrees",
                    message: error.to_string(),
                })
        })
    }

    fn create_named_snapshot(
        &self,
        name: String,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.create_named_snapshot(name))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::create_named_snapshot",
                    message: error.to_string(),
                })
        })
    }

    fn restore_checkpoint(
        &self,
        checkpoint: parchmint_domain::CheckpointId,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.restore_checkpoint(checkpoint))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::restore_checkpoint",
                    message: error.to_string(),
                })
        })
    }

    fn restore_document_checkpoint(
        &self,
        checkpoint: parchmint_domain::CheckpointId,
        document: DocumentId,
    ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
        let ports = self.ports.clone();
        Box::pin(async move {
            let access = ports.access().map_err(PortError::from)?;
            access
                .workflows(|workflows| workflows.restore_document_checkpoint(checkpoint, document))
                .map_err(PortError::from)?
                .map(|result| result.snapshot)
                .map_err(|error| PortError::Failed {
                    service: "ProjectWorkflowPort::restore_document_checkpoint",
                    message: error.to_string(),
                })
        })
    }
}

fn application_error(error: ApplicationError) -> PortError {
    PortError::Failed {
        service: "ProjectCommandDispatcher::execute",
        message: error.to_string(),
    }
}

struct StableIdResolvers {
    nodes: BTreeMap<String, NodeId>,
    deleted_nodes: BTreeMap<String, NodeId>,
    documents: BTreeMap<String, DocumentId>,
    node_documents: BTreeMap<NodeId, DocumentId>,
    metadata_fields: BTreeMap<String, MetadataFieldId>,
    styles: BTreeMap<String, StyleId>,
}

impl StableIdResolvers {
    fn from_snapshot(snapshot: &ProjectSnapshot) -> Self {
        let mut nodes = BTreeMap::new();
        let mut node_documents = BTreeMap::new();
        for (id, node) in snapshot.project.nodes.iter() {
            nodes.insert(stable_id_string(id.as_bytes()), *id);
            if let NodeKind::Document(document) = node.kind {
                node_documents.insert(*id, document);
            }
        }
        Self {
            nodes,
            deleted_nodes: snapshot
                .project
                .deleted
                .keys()
                .map(|id| (stable_id_string(id.as_bytes()), *id))
                .collect(),
            documents: snapshot
                .document_summaries
                .iter()
                .map(|document| {
                    (
                        stable_id_string(document.document_id.as_bytes()),
                        document.document_id,
                    )
                })
                .chain(snapshot.documents.iter().map(|document| {
                    (
                        stable_id_string(document.document_id.as_bytes()),
                        document.document_id,
                    )
                }))
                .collect(),
            node_documents,
            metadata_fields: snapshot
                .project
                .metadata
                .iter()
                .map(|field| (stable_id_string(field.id.as_bytes()), field.id))
                .collect(),
            styles: snapshot
                .project
                .styles
                .iter()
                .map(|style| (stable_id_string(style.id.as_bytes()), style.id))
                .collect(),
        }
    }

    fn node(&self, ui_id: &str) -> Result<NodeId, ProjectRuntimeError> {
        self.nodes
            .get(ui_id)
            .copied()
            .ok_or_else(|| unknown_id(StableIdKind::Node, ui_id))
    }

    fn deleted_node(&self, ui_id: &str) -> Result<NodeId, ProjectRuntimeError> {
        self.deleted_nodes
            .get(ui_id)
            .copied()
            .ok_or_else(|| unknown_id(StableIdKind::DeletedNode, ui_id))
    }

    fn document(&self, ui_id: &str) -> Result<DocumentId, ProjectRuntimeError> {
        self.documents
            .get(ui_id)
            .copied()
            .ok_or_else(|| unknown_id(StableIdKind::Document, ui_id))
    }

    fn document_for_node(&self, node: NodeId) -> Result<DocumentId, ProjectRuntimeError> {
        let document =
            self.node_documents
                .get(&node)
                .copied()
                .ok_or(ProjectRuntimeError::InvalidEffect(
                    "only document nodes can be opened in an editor pane",
                ))?;
        if self
            .documents
            .values()
            .any(|candidate| *candidate == document)
        {
            Ok(document)
        } else {
            Err(unknown_id(
                StableIdKind::Document,
                stable_id_string(document.as_bytes()),
            ))
        }
    }

    fn metadata_field(&self, ui_id: &str) -> Result<MetadataFieldId, ProjectRuntimeError> {
        self.metadata_fields
            .get(ui_id)
            .copied()
            .ok_or_else(|| unknown_id(StableIdKind::MetadataField, ui_id))
    }

    fn style(&self, ui_id: &str) -> Result<StyleId, ProjectRuntimeError> {
        self.styles
            .get(ui_id)
            .copied()
            .ok_or_else(|| unknown_id(StableIdKind::Style, ui_id))
    }
}

fn unknown_id(kind: StableIdKind, ui_id: impl Into<String>) -> ProjectRuntimeError {
    ProjectRuntimeError::UnknownStableId {
        kind,
        ui_id: ui_id.into(),
    }
}

fn resolve_distinct_nodes(
    resolvers: &StableIdResolvers,
    ids: Vec<String>,
) -> Result<Vec<NodeId>, ProjectRuntimeError> {
    let mut seen = BTreeSet::new();
    ids.into_iter()
        .map(|id| resolvers.node(&id))
        .filter(|resolved| resolved.as_ref().is_err() || seen.insert(*resolved.as_ref().unwrap()))
        .collect()
}

fn plan_moves(
    snapshot: &ProjectSnapshot,
    resolvers: &StableIdResolvers,
    nodes: Vec<NodeId>,
    destination: DragDestination,
) -> Result<Vec<ProjectCommand>, ProjectRuntimeError> {
    let mut simulated = snapshot.project.clone();
    let mut commands = Vec::with_capacity(nodes.len());
    let mut nodes = nodes;
    if matches!(destination, DragDestination::AfterSibling(_)) {
        nodes.reverse();
    }
    for node in nodes {
        let (parent, index) =
            match &destination {
                DragDestination::IntoGroup(target) => {
                    let parent = resolvers.node(target)?;
                    (parent, simulated.nodes.children(parent).len())
                }
                DragDestination::BeforeSibling(target) => {
                    let sibling = resolvers.node(target)?;
                    let parent = simulated.nodes.parent(sibling).ok_or(
                        ProjectRuntimeError::InvalidEffect("a fixed root cannot be a move sibling"),
                    )?;
                    let index = simulated
                        .nodes
                        .children(parent)
                        .iter()
                        .position(|candidate| *candidate == sibling)
                        .ok_or(ProjectRuntimeError::InvalidEffect(
                            "move sibling is absent from its parent",
                        ))?;
                    let old_index = simulated
                        .nodes
                        .parent(node)
                        .filter(|old_parent| *old_parent == parent)
                        .and_then(|_| {
                            simulated
                                .nodes
                                .children(parent)
                                .iter()
                                .position(|candidate| *candidate == node)
                        });
                    let index = if old_index.is_some_and(|old| old < index) {
                        index.saturating_sub(1)
                    } else {
                        index
                    };
                    (parent, index)
                }
                DragDestination::AfterSibling(target) => {
                    let sibling = resolvers.node(target)?;
                    let parent = simulated.nodes.parent(sibling).ok_or(
                        ProjectRuntimeError::InvalidEffect("a fixed root cannot be a move sibling"),
                    )?;
                    let mut index = simulated
                        .nodes
                        .children(parent)
                        .iter()
                        .position(|candidate| *candidate == sibling)
                        .ok_or(ProjectRuntimeError::InvalidEffect(
                            "move sibling is absent from its parent",
                        ))?
                        .saturating_add(1);
                    let old_index = simulated
                        .nodes
                        .parent(node)
                        .filter(|old_parent| *old_parent == parent)
                        .and_then(|_| {
                            simulated
                                .nodes
                                .children(parent)
                                .iter()
                                .position(|candidate| *candidate == node)
                        });
                    if old_index.is_some_and(|old| old < index) {
                        index = index.saturating_sub(1);
                    }
                    (parent, index)
                }
                DragDestination::EditorPane(_) => {
                    unreachable!("editor drops resolve before planning")
                }
            };
        let old_parent = simulated
            .nodes
            .parent(node)
            .ok_or(ProjectRuntimeError::InvalidEffect(
                "a fixed root cannot be moved",
            ))?;
        let old_index = simulated
            .nodes
            .children(old_parent)
            .iter()
            .position(|candidate| *candidate == node)
            .ok_or(ProjectRuntimeError::InvalidEffect(
                "move source is absent from its parent",
            ))?;
        let available_slots = simulated
            .nodes
            .children(parent)
            .len()
            .saturating_sub(usize::from(old_parent == parent));
        let index = index.min(available_slots);
        if old_parent == parent && old_index == index {
            continue;
        }
        let command = ProjectCommand::move_node(node, parent, index);
        simulated = apply_project_command(&simulated, simulated.revision, command.clone())
            .map_err(|error| ProjectRuntimeError::Port {
                service: "apply_project_command move validation",
                message: error.to_string(),
            })?
            .project;
        commands.push(command);
    }
    Ok(commands)
}

fn paste_location(
    snapshot: &ProjectSnapshot,
    resolvers: &StableIdResolvers,
    destination: &DragDestination,
) -> Result<(NodeId, usize), ProjectRuntimeError> {
    match destination {
        DragDestination::IntoGroup(target) => {
            let parent = resolvers.node(target)?;
            if !snapshot
                .project
                .nodes
                .get(parent)
                .is_some_and(|node| node.kind.can_have_children())
            {
                return Err(ProjectRuntimeError::InvalidEffect(
                    "paste destination is not a container",
                ));
            }
            Ok((parent, snapshot.project.nodes.children(parent).len()))
        }
        DragDestination::BeforeSibling(target) | DragDestination::AfterSibling(target) => {
            let sibling = resolvers.node(target)?;
            let parent = snapshot.project.nodes.parent(sibling).ok_or(
                ProjectRuntimeError::InvalidEffect("a fixed root cannot be a paste sibling"),
            )?;
            let index = snapshot
                .project
                .nodes
                .children(parent)
                .iter()
                .position(|candidate| *candidate == sibling)
                .ok_or(ProjectRuntimeError::InvalidEffect(
                    "paste sibling is absent from its parent",
                ))?;
            Ok((
                parent,
                index + usize::from(matches!(destination, DragDestination::AfterSibling(_))),
            ))
        }
        DragDestination::EditorPane(_) => Err(ProjectRuntimeError::InvalidEffect(
            "tree clipboard cannot paste into an editor pane",
        )),
    }
}

fn validate_restore_location(
    snapshot: &ProjectSnapshot,
    resolvers: &StableIdResolvers,
    node: NodeId,
    location: &RestoreLocation,
) -> Result<(), ProjectRuntimeError> {
    let tombstone =
        snapshot.project.deleted.get(&node).ok_or_else(|| {
            unknown_id(StableIdKind::DeletedNode, stable_id_string(node.as_bytes()))
        })?;
    match location {
        RestoreLocation::FormerParent(parent) => {
            let requested = resolvers.node(parent)?;
            let live_container = snapshot
                .project
                .nodes
                .get(requested)
                .is_some_and(|node| node.kind.can_have_children());
            if requested != tombstone.former_parent || !live_container {
                return Err(ProjectRuntimeError::InvalidEffect(
                    "restore former parent no longer matches the tombstone",
                ));
            }
        }
        RestoreLocation::SectionRoot(root) => {
            let requested = resolvers.node(root)?;
            if requested != tombstone.section.root_id() {
                return Err(ProjectRuntimeError::InvalidEffect(
                    "restore fallback does not match the tombstone section",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn canonical_load(
    snapshot: &ProjectSnapshot,
    document: DocumentId,
) -> Result<CanonicalDocumentLoad, ProjectRuntimeError> {
    let source = snapshot
        .documents
        .iter()
        .find(|candidate| candidate.document_id == document)
        .ok_or_else(|| {
            unknown_id(
                StableIdKind::Document,
                stable_id_string(document.as_bytes()),
            )
        })?;
    let mut load = CanonicalDocumentLoad::new(document, source.body.clone());
    load.revision = source.revision;
    load.comments = source.comments.clone();
    load.styles = StyleCatalogProjection::new(snapshot.project.styles.clone());
    Ok(load)
}

fn selection(start: u64, end: u64) -> EditorSelection {
    EditorSelection::new(DocumentPosition::from(start), DocumentPosition::from(end))
}

fn research_html(
    question: &str,
    answer: &str,
    sources: &[parchmint_assistant_api::WebCitation],
    form: crate::ResearchImportForm,
    retrieved_at: u64,
) -> Result<String, ProjectRuntimeError> {
    fn escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\n', "<br>")
    }
    let timestamp = i64::try_from(retrieved_at)
        .ok()
        .and_then(|value| chrono::DateTime::from_timestamp(value, 0))
        .ok_or(ProjectRuntimeError::InvalidEffect(
            "Research source date is unavailable",
        ))?;
    if sources.len() > 64
        || sources
            .iter()
            .any(|source| !source.url.starts_with("https://") || source.url.len() > 4096)
    {
        return Err(ProjectRuntimeError::InvalidEffect(
            "Research source links are invalid",
        ));
    }
    let mut body = match form {
        crate::ResearchImportForm::Summary => {
            crate::assistant_markdown::research_html(answer, sources)
        }
        crate::ResearchImportForm::SourceLink | crate::ResearchImportForm::Original => {
            let label = if form == crate::ResearchImportForm::Original {
                "Original source stored in this project"
            } else {
                "Source links; original content is not copied"
            };
            format!("<p>{label}</p><p>Question: {}</p>", escape(question))
        }
    };
    if !sources.is_empty() {
        body.push_str(&format!(
            "<p>Sources · {}</p>",
            timestamp.format("%Y-%m-%d UTC")
        ));
    }
    for source in sources {
        body.push_str(&format!(
            "<p><a href=\"{}\">{}</a></p>",
            escape(&source.url),
            escape(&source.title)
        ));
    }
    Ok(body)
}

fn generated_node_id(snapshot: &ProjectSnapshot, operation: u64) -> NodeId {
    let mut ordinal = 0_u64;
    loop {
        let candidate = NodeId::from_bytes(derived_id_bytes(snapshot, operation, ordinal, 1));
        if node_id_is_available(snapshot, candidate) {
            return candidate;
        }
        ordinal = ordinal.saturating_add(1);
    }
}

fn research_import_id(nonce: [u8; 16], tag: u8) -> [u8; 16] {
    let mut input = [0_u8; 17];
    input[..16].copy_from_slice(&nonce);
    input[16] = tag;
    let hash = parchmint_project_format::ContentHash::of_bytes(&input);
    let mut id = [0; 16];
    id.copy_from_slice(&hash.as_bytes()[..16]);
    id
}

fn generated_document_id(snapshot: &ProjectSnapshot, operation: u64) -> DocumentId {
    let mut ordinal = 0_u64;
    loop {
        let candidate = DocumentId::from_bytes(derived_id_bytes(snapshot, operation, ordinal, 2));
        if snapshot
            .documents
            .iter()
            .all(|document| document.document_id != candidate)
        {
            return candidate;
        }
        ordinal = ordinal.saturating_add(1);
    }
}

fn derived_id_bytes(snapshot: &ProjectSnapshot, operation: u64, ordinal: u64, tag: u8) -> [u8; 16] {
    let mut left = 0xcbf2_9ce4_8422_2325_u64;
    let mut right = 0x8422_2325_cbf2_9ce4_u64;
    for byte in snapshot
        .project
        .id
        .as_bytes()
        .iter()
        .copied()
        .chain(snapshot.project.revision.value().to_be_bytes())
        .chain(operation.to_be_bytes())
        .chain(ordinal.to_be_bytes())
        .chain([tag])
    {
        left ^= u64::from(byte);
        left = left.wrapping_mul(0x100_0000_01b3);
        right ^= u64::from(byte.rotate_left(1));
        right = right.wrapping_mul(0x100_0000_01b3);
    }
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&left.to_be_bytes());
    bytes[8..].copy_from_slice(&right.to_be_bytes());
    bytes
}

fn node_id_is_available(snapshot: &ProjectSnapshot, candidate: NodeId) -> bool {
    !candidate.is_fixed_root()
        && !snapshot.project.nodes.contains(candidate)
        && !snapshot.project.deleted.values().any(|tombstone| {
            tombstone
                .subtree
                .iter()
                .any(|deleted| deleted.node.id == candidate)
        })
}

fn unsupported_project_effect(effect: &ProjectEffect) -> Option<UnsupportedEffect> {
    let (category, missing_boundary) = match effect {
        ProjectEffect::SearchProject { .. } => (
            UnsupportedCategory::Search,
            "generation-scoped SearchIndex completion feed",
        ),
        ProjectEffect::BuildReplacementPreview { .. }
        | ProjectEffect::ApplyGlobalReplacement { .. } => (
            UnsupportedCategory::Replacement,
            "revision-scoped GlobalReplacement completion feed",
        ),
        ProjectEffect::ExportEntireManuscript { .. }
        | ProjectEffect::ChooseExportDestination
        | ProjectEffect::CancelExport => (
            UnsupportedCategory::Export,
            "progress-bearing Exporter completion feed",
        ),
        ProjectEffect::OpenExportResult(_) | ProjectEffect::RevealExportResult(_) => (
            UnsupportedCategory::ExternalOpen,
            "validated export artifact path resolver",
        ),
        ProjectEffect::ReinitializeHistory => (
            UnsupportedCategory::History,
            "session-scoped History maintenance completion",
        ),
        _ => return None,
    };
    Some(UnsupportedEffect {
        category,
        missing_boundary,
    })
}

fn parse_assistant_anchor(
    source: &parchmint_assistant_api::ContextPassage,
) -> Result<FindMatch, ProjectRuntimeError> {
    let invalid = || ProjectRuntimeError::InvalidEffect("assistant passage anchor is invalid");
    let anchor = source.anchor.as_deref().ok_or_else(invalid)?;
    let mut parts = anchor.split(':');
    if parts.next() != Some("text") {
        return Err(invalid());
    }
    let start = parts
        .next()
        .ok_or_else(invalid)?
        .parse::<u64>()
        .map_err(|_| invalid())?;
    let end = parts
        .next()
        .ok_or_else(invalid)?
        .parse::<u64>()
        .map_err(|_| invalid())?;
    let length = u64::try_from(source.text.chars().count()).map_err(|_| invalid())?;
    if parts.next().is_some()
        || length == 0
        || length > 1200
        || end.checked_sub(start) != Some(length)
    {
        return Err(invalid());
    }
    Ok(FindMatch::new(start, end))
}

fn parse_search_match_id(match_id: &str) -> Result<(String, FindMatch, u64), ProjectRuntimeError> {
    let parts = match_id.split(':').collect::<Vec<_>>();
    if parts.len() != 6 || parts[0].len() != 32 || parts[1].len() != 32 {
        return Err(ProjectRuntimeError::InvalidEffect(
            "search result identity is malformed",
        ));
    }
    let start = parts[3]
        .parse::<u64>()
        .map_err(|_| ProjectRuntimeError::InvalidEffect("search result start is malformed"))?;
    let end = parts[4]
        .parse::<u64>()
        .map_err(|_| ProjectRuntimeError::InvalidEffect("search result end is malformed"))?;
    let revision = parts[5]
        .parse::<u64>()
        .map_err(|_| ProjectRuntimeError::InvalidEffect("search result revision is malformed"))?;
    if start > end {
        return Err(ProjectRuntimeError::InvalidEffect(
            "search result range is reversed",
        ));
    }
    Ok((parts[0].to_owned(), FindMatch::new(start, end), revision))
}

fn parse_stable_hex(value: &str, field: &'static str) -> Result<[u8; 16], ProjectRuntimeError> {
    parchmint_domain::decode_stable_id(value).ok_or(ProjectRuntimeError::InvalidEffect(field))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use iced::futures::executor::block_on;
    use parchmint_application::{DocumentSnapshot, DocumentVisibility};
    use parchmint_domain::{
        DocumentId, MetadataFieldDefinition, MetadataTextKind, NodeId, Project, ProjectId,
    };
    use parchmint_editor_api::{
        BlockId, CanonicalComment, CommentId, EditorRevision, EditorSelection,
    };
    use parchmint_preferences::ResolvedAppearance;

    use crate::SpellingDecoration;

    use super::*;

    #[test]
    fn assistant_passage_anchor_rejects_malformed_or_inconsistent_ranges() {
        let mut source = parchmint_assistant_api::ContextPassage {
            source_id: "S1".into(),
            document_id: "document".into(),
            document_revision: 1,
            section: parchmint_assistant_api::ProjectSection::Lore,
            title: "Lore".into(),
            anchor: Some("text:4:6".into()),
            text: "🌊é".into(),
            original: None,
        };
        assert_eq!(
            parse_assistant_anchor(&source).unwrap(),
            FindMatch::new(4, 6)
        );
        for invalid in [
            "text:6:4",
            "text:4:7",
            "text:4:6:1",
            "other:4:6",
            "text:0:999999",
        ] {
            source.anchor = Some(invalid.into());
            assert!(parse_assistant_anchor(&source).is_err());
        }
    }

    #[test]
    fn research_import_escapes_untrusted_text_and_retains_source_provenance() {
        let generated = research_html(
            "Draft a harbor",
            "A fictional harbor.",
            &[],
            crate::ResearchImportForm::Summary,
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(generated, "<p>A fictional harbor.</p>");
        use parchmint_project_format::{CanonicalCodec, ProjectFormatCodec};
        let sources = vec![parchmint_assistant_api::WebCitation {
            url: "https://example.com/article?a=1&b=2".into(),
            title: "Source & title".into(),
            start_index: None,
            end_index: None,
        }];
        let body = research_html(
            "What <happened>?",
            "<script>not markup</script>",
            &sources,
            crate::ResearchImportForm::Summary,
            1_700_000_000,
        )
        .unwrap();
        assert!(body.contains("&lt;script&gt;"));
        assert!(body.contains("https://example.com/article?a=1&amp;b=2"));
        assert!(body.contains("Sources · 2023-11-14 UTC"));
        assert!(!body.contains("Question:"));
        ProjectFormatCodec::default()
            .decode_document(body.as_bytes())
            .unwrap();
        let cited = vec![parchmint_assistant_api::WebCitation {
            start_index: Some(0),
            end_index: Some(5),
            ..sources[0].clone()
        }];
        let body = research_html(
            "q",
            "Claim and evidence",
            &cited,
            crate::ResearchImportForm::Summary,
            1_700_000_000,
        )
        .unwrap();
        assert!(body.contains(">Claim</a> and evidence"));
        let invalid = vec![parchmint_assistant_api::WebCitation {
            url: "http://example.com".into(),
            ..sources[0].clone()
        }];
        assert!(
            research_html(
                "q",
                "a",
                &invalid,
                crate::ResearchImportForm::Summary,
                1_700_000_000
            )
            .is_err()
        );
    }

    #[test]
    fn research_summary_markdown_opens_as_editable_supported_formatting() {
        use parchmint_project_format::{CanonicalCodec, ProjectFormatCodec};
        let body = research_html("Draft notes", "# Harbor\n\n**Keep** the *light*.\n\n- First\n  - Nested\n- Second\n\n> Remember the tide.\n\nUse `code` and ~~old~~.\n\n[Safe](https://example.com) [Unsafe](javascript:alert)\n\n![alt](https://example.com/pixel.png)\n\n<script>inert</script>", &[], crate::ResearchImportForm::Summary, 1_700_000_000).unwrap();
        assert!(body.contains("<h1>Harbor</h1>"));
        assert!(body.contains("<strong>Keep</strong>"));
        assert!(body.contains("<em>light</em>"));
        assert!(body.contains("<li>First"));
        assert!(body.contains("<li>Nested"));
        assert!(body.contains("<blockquote>Remember the tide.</blockquote>"));
        assert!(body.contains("data-font-family=\"monospace\""));
        assert!(body.contains("<s>old</s>"));
        assert!(body.contains("href=\"https://example.com\""));
        assert!(!body.contains("javascript:"));
        assert!(!body.contains("<img"));
        assert!(!body.contains("<script>"));
        assert!(body.contains("&lt;script&gt;"));
        ProjectFormatCodec::default()
            .decode_document(body.as_bytes())
            .unwrap();
        let editor = parchmint_editor_core::EditorCoreSession::open(CanonicalDocumentLoad::new(
            DocumentId::from_bytes([91; 16]),
            body,
        ))
        .unwrap();
        let saved = editor.canonical_projection();
        assert!(saved.body().contains("<strong>Keep</strong>"));
        assert!(!saved.body().contains("**Keep**"));
    }

    #[test]
    fn user_errors_keep_the_cause_without_service_names() {
        let error = ProjectRuntimeError::Port {
            service: "ProjectWorkflowPort::create_named_snapshot",
            message: "History storage is unavailable".into(),
        };
        assert_eq!(
            error.user_message(),
            "The action could not complete: History storage is unavailable"
        );
        assert!(
            error
                .to_string()
                .contains("ProjectWorkflowPort::create_named_snapshot")
        );
    }

    struct FakePorts {
        current: Mutex<bool>,
        snapshot: Mutex<ProjectSnapshot>,
        lazy_documents: Mutex<BTreeMap<DocumentId, DocumentSnapshot>>,
        duplicate_requests: Mutex<Vec<DuplicateSubtreesWorkflow>>,
        original_requests: Mutex<Vec<parchmint_ui_api::FetchResearchOriginalWorkflow>>,
        project_undo_calls: Mutex<u8>,
        project_redo_calls: Mutex<u8>,
        global_words: Mutex<Vec<String>>,
    }

    impl FakePorts {
        fn new(snapshot: ProjectSnapshot) -> Self {
            Self {
                current: Mutex::new(true),
                snapshot: Mutex::new(snapshot),
                lazy_documents: Mutex::new(BTreeMap::new()),
                duplicate_requests: Mutex::new(Vec::new()),
                original_requests: Mutex::new(Vec::new()),
                project_undo_calls: Mutex::new(0),
                project_redo_calls: Mutex::new(0),
                global_words: Mutex::new(Vec::new()),
            }
        }

        fn retire(&self) {
            *self.current.lock().expect("current mutex poisoned") = false;
        }

        fn replace_snapshot(&self, snapshot: ProjectSnapshot) {
            *self.snapshot.lock().expect("snapshot mutex poisoned") = snapshot;
        }

        fn add_lazy_document(&self, document: DocumentSnapshot) {
            self.lazy_documents
                .lock()
                .expect("lazy documents mutex poisoned")
                .insert(document.document_id, document);
        }
    }

    impl RuntimeProjectPorts for FakePorts {
        fn fetch_research_original(
            &self,
            request: parchmint_ui_api::FetchResearchOriginalWorkflow,
        ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
            let result = self.authorize().map(|_| {
                self.original_requests.lock().unwrap().push(request);
                self.snapshot.lock().unwrap().clone()
            });
            Box::pin(async move { result })
        }
        fn authorize(&self) -> Result<(), PortError> {
            if *self.current.lock().expect("current mutex poisoned") {
                Ok(())
            } else {
                Err(PortError::Stale {
                    session_id: 7,
                    generation: 3,
                })
            }
        }

        fn snapshot(&self) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
            let result = self.authorize().map(|_| {
                self.snapshot
                    .lock()
                    .expect("snapshot mutex poisoned")
                    .clone()
            });
            Box::pin(async move { result })
        }

        fn load_document(
            &self,
            document: DocumentId,
        ) -> RuntimeFuture<Result<DocumentSnapshot, PortError>> {
            let result = self.authorize().and_then(|_| {
                let mut snapshot = self.snapshot.lock().expect("snapshot mutex poisoned");
                if let Some(loaded) = snapshot
                    .documents
                    .iter()
                    .find(|candidate| candidate.document_id == document)
                    .cloned()
                {
                    return Ok(loaded);
                }
                let loaded = self
                    .lazy_documents
                    .lock()
                    .expect("lazy documents mutex poisoned")
                    .get(&document)
                    .cloned()
                    .ok_or_else(|| PortError::Failed {
                        service: "fake document loader",
                        message: "document body is not loaded".into(),
                    })?;
                snapshot.documents.push(loaded.clone());
                Ok(loaded)
            });
            Box::pin(async move { result })
        }

        fn execute(&self, command: ProjectCommand) -> RuntimeFuture<Result<(), PortError>> {
            let result = self.authorize().and_then(|_| {
                let mut snapshot = self.snapshot.lock().expect("snapshot mutex poisoned");
                let applied =
                    apply_project_command(&snapshot.project, snapshot.project.revision, command)
                        .map_err(|error| PortError::Failed {
                            service: "fake command dispatcher",
                            message: error.to_string(),
                        })?;
                snapshot.project = applied.project;
                Ok(())
            });
            Box::pin(async move { result })
        }

        fn undo(&self) -> RuntimeFuture<Result<(), PortError>> {
            let result = self.authorize().map(|_| {
                let mut calls = self
                    .project_undo_calls
                    .lock()
                    .expect("project undo calls mutex poisoned");
                *calls = calls.saturating_add(1);
            });
            Box::pin(async move { result })
        }

        fn redo(&self) -> RuntimeFuture<Result<(), PortError>> {
            let result = self.authorize().map(|_| {
                let mut calls = self
                    .project_redo_calls
                    .lock()
                    .expect("project redo calls mutex poisoned");
                *calls = calls.saturating_add(1);
            });
            Box::pin(async move { result })
        }

        fn save(&self, _kind: ProjectSaveKind) -> RuntimeFuture<Result<u64, PortError>> {
            let result = self.authorize().map(|_| {
                self.snapshot
                    .lock()
                    .expect("snapshot mutex poisoned")
                    .project
                    .revision
                    .value()
            });
            Box::pin(async move { result })
        }

        fn set_appearance(
            &self,
            mode: AppearanceMode,
        ) -> RuntimeFuture<Result<ThemeSnapshot, PortError>> {
            let result = self.authorize().map(|_| {
                ThemeSnapshot::new(
                    match mode {
                        AppearanceMode::Dark => ResolvedAppearance::Dark,
                        AppearanceMode::System | AppearanceMode::Light => ResolvedAppearance::Light,
                    },
                    1,
                )
            });
            Box::pin(async move { result })
        }

        fn global_dictionary(&self) -> RuntimeFuture<Result<Vec<String>, PortError>> {
            let result = self
                .authorize()
                .map(|_| self.global_words.lock().unwrap().clone());
            Box::pin(async move { result })
        }

        fn update_global_dictionary(
            &self,
            word: String,
            add: bool,
        ) -> RuntimeFuture<Result<(), PortError>> {
            let result = self.authorize().map(|_| {
                let mut words = self.global_words.lock().unwrap();
                if add {
                    if !words.contains(&word) {
                        words.push(word);
                    }
                } else {
                    words.retain(|entry| entry != &word);
                }
            });
            Box::pin(async move { result })
        }

        fn create_document(
            &self,
            request: CreateDocumentWorkflow,
        ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
            let result = self.authorize().and_then(|_| {
                let mut snapshot = self.snapshot.lock().expect("snapshot mutex poisoned");
                let applied = apply_project_command(
                    &snapshot.project,
                    snapshot.project.revision,
                    ProjectCommand::create_document(
                        request.node,
                        request.document,
                        request.parent,
                        request.index,
                        request.title,
                    ),
                )
                .map_err(|error| PortError::Failed {
                    service: "fake document workflow",
                    message: error.to_string(),
                })?;
                snapshot.project = applied.project;
                snapshot.documents.push(DocumentSnapshot {
                    comments: Vec::new(),
                    document_id: request.document,
                    body: "<p></p>".to_owned(),
                    revision: EditorRevision::from(0),
                    visibility: DocumentVisibility::Open,
                });
                Ok(snapshot.clone())
            });
            Box::pin(async move { result })
        }

        fn move_nodes(
            &self,
            request: MoveNodesWorkflow,
        ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
            let result = self.authorize().and_then(|_| {
                let mut snapshot = self.snapshot.lock().expect("snapshot mutex poisoned");
                let mut project = snapshot.project.clone();
                for movement in request.moves {
                    project = apply_project_command(
                        &project,
                        project.revision,
                        ProjectCommand::move_node(movement.node, movement.parent, movement.index),
                    )
                    .map_err(|error| PortError::Failed {
                        service: "fake move workflow",
                        message: error.to_string(),
                    })?
                    .project;
                }
                snapshot.project = project;
                Ok(snapshot.clone())
            });
            Box::pin(async move { result })
        }

        fn delete_subtrees(
            &self,
            request: DeleteSubtreesWorkflow,
        ) -> RuntimeFuture<Result<ProjectSnapshot, PortError>> {
            let result = self.authorize().and_then(|_| {
                let mut snapshot = self.snapshot.lock().expect("snapshot mutex poisoned");
                let checkpoint = parchmint_domain::CheckpointId::from_bytes([0x77; 16]);
                let mut project = snapshot.project.clone();
                for node in request.nodes {
                    project = apply_project_command(
                        &project,
                        project.revision,
                        ProjectCommand::delete_node_from_checkpoint(
                            node,
                            request.deleted_at_unix_millis,
                            checkpoint,
                        ),
                    )
                    .map_err(|error| PortError::Failed {
                        service: "fake delete workflow",
                        message: error.to_string(),
                    })?
                    .project;
                }
                snapshot.project = project;
                Ok(snapshot.clone())
            });
            Box::pin(async move { result })
        }

        fn duplicate_subtrees(
            &self,
            request: DuplicateSubtreesWorkflow,
        ) -> RuntimeFuture<Result<DuplicateWorkflowResult, PortError>> {
            let result = self.authorize().map(|_| {
                let created_roots = request.sources.clone();
                self.duplicate_requests
                    .lock()
                    .expect("duplicate request mutex poisoned")
                    .push(request);
                DuplicateWorkflowResult {
                    snapshot: self
                        .snapshot
                        .lock()
                        .expect("snapshot mutex poisoned")
                        .clone(),
                    created_roots,
                }
            });
            Box::pin(async move { result })
        }
    }

    fn executor(snapshot: ProjectSnapshot) -> (NativeProjectEffectExecutor, Arc<FakePorts>) {
        let ports = Arc::new(FakePorts::new(snapshot.clone()));
        (
            NativeProjectEffectExecutor {
                ports: ports.clone(),
                snapshot: Arc::new(snapshot),
                operation_sequence: Arc::new(AtomicU64::new(0)),
            },
            ports,
        )
    }

    #[test]
    fn dictionary_settings_route_global_words_to_preferences_and_project_words_to_commands() {
        let (snapshot, _, _, _) = fixture();
        let revision = snapshot.project.revision;
        let (mut executor, ports) = executor(snapshot);
        assert_eq!(
            block_on(executor.clone().execute_project_effect(
                ProjectEffect::UpdateGlobalDictionaryWord {
                    word: "airship".into(),
                    add: true
                }
            ))
            .unwrap(),
            ProjectEffectCompletion::GlobalDictionaryWords(vec!["airship".into()])
        );
        assert_eq!(ports.snapshot.lock().unwrap().project.revision, revision);
        assert!(
            ports
                .snapshot
                .lock()
                .unwrap()
                .project
                .dictionary
                .iter()
                .next()
                .is_none()
        );
        block_on(
            executor
                .clone()
                .execute_project_effect(ProjectEffect::UpdateDictionaryWord {
                    word: "harbor".into(),
                    add: true,
                }),
        )
        .unwrap();
        assert!(
            ports
                .snapshot
                .lock()
                .unwrap()
                .project
                .dictionary
                .contains("harbor")
        );
        executor.snapshot = Arc::new(ports.snapshot.lock().unwrap().clone());
        assert_eq!(
            block_on(
                executor.execute_project_effect(ProjectEffect::UpdateGlobalDictionaryWord {
                    word: "airship".into(),
                    add: false
                })
            )
            .unwrap(),
            ProjectEffectCompletion::GlobalDictionaryWords(Vec::new())
        );
        assert!(
            ports
                .snapshot
                .lock()
                .unwrap()
                .project
                .dictionary
                .contains("harbor")
        );
    }

    fn fixture() -> (ProjectSnapshot, NodeId, DocumentId, MetadataFieldId) {
        let mut project = Project::new(ProjectId::from_bytes([1; 16]));
        let node = NodeId::from_bytes([3; 16]);
        let document = DocumentId::from_bytes([4; 16]);
        let field = MetadataFieldId::from_bytes([5; 16]);
        project
            .nodes
            .try_insert_document(node, document, NodeId::manuscript_root(), 0, "Chapter One")
            .expect("fixture document inserts");
        project
            .metadata
            .upsert(MetadataFieldDefinition {
                id: field,
                label: "Status".to_owned(),
                description: None,
                applicability: parchmint_domain::MetadataApplicability::Documents,
                text_kind: MetadataTextKind::SingleLine,
                default_value: None,
                visible_on_cards: true,
            })
            .expect("fixture metadata inserts");
        let snapshot = ProjectSnapshot {
            project,
            document_summaries: Vec::new(),
            documents: vec![DocumentSnapshot {
                comments: Vec::new(),
                document_id: document,
                body: "hello".to_owned(),
                revision: EditorRevision::from(1),
                visibility: DocumentVisibility::Open,
            }],
            styles_css: String::new(),
        };
        (snapshot, node, document, field)
    }

    #[test]
    fn canonical_load_hydrates_revision_comments_and_styles_for_initial_mounts() {
        let (mut snapshot, _, document, _) = fixture();
        snapshot.documents[0].revision = EditorRevision::from(7);
        snapshot.documents[0].comments.push(CanonicalComment::new(
            CommentId::from_bytes([8; 16]),
            EditorSelection::new(0.into(), 5.into()),
            "Hydrated",
            BlockId::from_bytes(*document.as_bytes()),
        ));

        let load = canonical_load(&snapshot, document).unwrap();

        assert_eq!(load.revision, EditorRevision::from(7));
        assert_eq!(load.comments, snapshot.documents[0].comments);
        assert_eq!(
            load.styles,
            StyleCatalogProjection::new(snapshot.project.styles.clone())
        );
    }

    #[test]
    fn mount_document_loads_a_summary_only_document_on_demand() {
        let (mut snapshot, _, document, _) = fixture();
        let lazy = snapshot.documents.pop().expect("fixture body");
        snapshot
            .document_summaries
            .push(parchmint_ui_api::DocumentSummary {
                document_id: document,
                revision: lazy.revision,
                visibility: lazy.visibility,
                content_hash: None,
                word_count: parchmint_ui_api::DocumentWordCount::Known(1),
            });
        let (executor, ports) = executor(snapshot);
        ports.add_lazy_document(lazy);

        let completion = block_on(executor.execute_editor_effect(EditorEffect::MountDocument {
            pane: EditorPane::Primary,
            view: ViewId::from_bytes([17; 16]),
            document_id: stable_id_string(document.as_bytes()),
        }))
        .expect("summary-only document should load through the session port");
        let EditorEffectCompletion::Intent(EditorRuntimeIntent::Mount { load, .. }) = completion
        else {
            panic!("expected mount completion")
        };
        assert_eq!(load.document_id, document);
        assert_eq!(load.body, "hello");
    }

    #[test]
    fn project_open_document_effect_hydrates_and_returns_a_refreshed_snapshot() {
        let (mut snapshot, _, _, _) = fixture();
        let node = NodeId::from_bytes([18; 16]);
        let document = DocumentId::from_bytes([19; 16]);
        snapshot
            .project
            .nodes
            .try_insert_document(node, document, NodeId::manuscript_root(), 1, "Chapter Two")
            .unwrap();
        snapshot
            .document_summaries
            .push(parchmint_ui_api::DocumentSummary {
                document_id: document,
                revision: EditorRevision::from(3),
                visibility: DocumentVisibility::Closed,
                content_hash: None,
                word_count: parchmint_ui_api::DocumentWordCount::Known(2),
            });
        let (executor, ports) = executor(snapshot);
        ports.add_lazy_document(DocumentSnapshot {
            document_id: document,
            body: "second chapter".into(),
            comments: Vec::new(),
            revision: EditorRevision::from(3),
            visibility: DocumentVisibility::Closed,
        });

        let completion = block_on(executor.execute_project_effect(
            ProjectEffect::OpenDocumentInPrimary(stable_id_string(document.as_bytes())),
        ))
        .unwrap();
        let ProjectEffectCompletion::OpenDocuments {
            snapshot,
            documents,
        } = completion
        else {
            panic!("expected hydrated document completion")
        };
        assert!(
            snapshot
                .documents
                .iter()
                .any(|loaded| loaded.document_id == document)
        );
        assert_eq!(documents[0].load.body, "second chapter");
    }

    #[test]
    fn summary_hydration_does_not_make_search_navigation_snapshot_stale() {
        let (mut snapshot, _, _, _) = fixture();
        let node = NodeId::from_bytes([20; 16]);
        let document = DocumentId::from_bytes([21; 16]);
        snapshot
            .project
            .nodes
            .try_insert_document(
                node,
                document,
                NodeId::manuscript_root(),
                1,
                "Search Target",
            )
            .unwrap();
        snapshot
            .document_summaries
            .push(parchmint_ui_api::DocumentSummary {
                document_id: document,
                revision: EditorRevision::from(1),
                visibility: DocumentVisibility::Closed,
                content_hash: None,
                word_count: parchmint_ui_api::DocumentWordCount::Pending,
            });
        let (executor, ports) = executor(snapshot.clone());
        let mut hydrated = snapshot;
        hydrated.document_summaries.last_mut().unwrap().word_count =
            parchmint_ui_api::DocumentWordCount::Known(1);
        hydrated.document_summaries.last_mut().unwrap().content_hash = Some([8; 32]);
        ports.replace_snapshot(hydrated);
        ports.add_lazy_document(DocumentSnapshot {
            document_id: document,
            body: "world".into(),
            comments: Vec::new(),
            revision: EditorRevision::from(1),
            visibility: DocumentVisibility::Closed,
        });
        let match_id = format!(
            "{}:{}:Body:0:5:1",
            stable_id_string(document.as_bytes()),
            stable_id_string(&[22; 16])
        );

        let completion = block_on(executor.execute_project_effect(
            ProjectEffect::NavigateSearchResult {
                match_id,
                revalidate_revision: true,
            },
        ))
        .unwrap();
        assert!(matches!(
            completion,
            ProjectEffectCompletion::NavigateSearch { document: mount, .. }
                if mount.load.body == "world"
        ));
    }

    #[test]
    fn refreshed_executor_uses_the_post_persist_snapshot_without_resetting_sequence() {
        let (snapshot, _, document, _) = fixture();
        let (executor, _) = executor(snapshot.clone());
        executor.operation_sequence.store(9, Ordering::SeqCst);
        let mut refreshed_snapshot = snapshot;
        refreshed_snapshot.documents[0].revision = EditorRevision::from(2);
        refreshed_snapshot.documents[0]
            .comments
            .push(CanonicalComment::new(
                CommentId::from_bytes([9; 16]),
                EditorSelection::new(0.into(), 5.into()),
                "Persisted",
                BlockId::from_bytes(*document.as_bytes()),
            ));

        let refreshed = executor.refreshed(Arc::new(refreshed_snapshot.clone()));

        assert_eq!(refreshed.snapshot, Arc::new(refreshed_snapshot));
        assert_eq!(refreshed.operation_sequence.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn resolver_accepts_only_snapshot_derived_ui_ids() {
        let (snapshot, node, document, field) = fixture();
        let resolver = StableIdResolvers::from_snapshot(&snapshot);

        let node_id = stable_id_string(node.as_bytes());
        assert_eq!(node_id, "03030303030303030303030303030303");
        assert_eq!(resolver.node(&node_id), Ok(node));
        assert_eq!(
            resolver.document(&stable_id_string(document.as_bytes())),
            Ok(document)
        );
        assert_eq!(
            resolver.metadata_field(&stable_id_string(field.as_bytes())),
            Ok(field)
        );
        assert!(matches!(
            resolver.node("03030303030303030303030303030304"),
            Err(ProjectRuntimeError::UnknownStableId {
                kind: StableIdKind::Node,
                ..
            })
        ));
    }

    #[test]
    fn stale_snapshot_is_rejected_before_id_resolution() {
        let (snapshot, node, _, _) = fixture();
        let (executor, ports) = executor(snapshot.clone());
        let mut newer = snapshot;
        newer.project.revision = ProjectRevision::from(9);
        ports.replace_snapshot(newer);

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::CommitNodeTitle {
                node_id: stable_id_string(node.as_bytes()),
                title: "Changed".to_owned(),
            }),
        );

        assert!(matches!(
            result,
            Err(ProjectRuntimeError::StaleSnapshot { .. })
        ));
    }

    #[test]
    fn project_actions_and_mounts_use_current_document_revisions_after_recovery() {
        let (snapshot, node, document, _) = fixture();
        let (executor, ports) = executor(snapshot.clone());
        let mut recovered = snapshot;
        recovered.documents[0].revision = EditorRevision::from(7);
        recovered.documents[0].body = "Recovered draft".to_owned();
        ports.replace_snapshot(recovered);

        let mount = block_on(executor.clone().execute_project_effect(
            ProjectEffect::OpenDocumentInPrimary(stable_id_string(document.as_bytes())),
        ))
        .unwrap();
        assert!(
            matches!(mount, ProjectEffectCompletion::OpenDocuments { documents, .. }
            if documents[0].load.body == "Recovered draft")
        );
        block_on(
            executor.execute_project_effect(ProjectEffect::CommitNodeTitle {
                node_id: stable_id_string(node.as_bytes()),
                title: "Chapter after recovery".to_owned(),
            }),
        )
        .unwrap();
        assert_eq!(
            block_on(ports.snapshot()).unwrap().documents[0].body,
            "Recovered draft"
        );
    }

    #[test]
    fn presentation_only_editor_effects_survive_an_unrelated_snapshot_change() {
        let (snapshot, _, _, _) = fixture();
        let (executor, ports) = executor(snapshot.clone());
        let mut newer = snapshot;
        newer.project.revision = ProjectRevision::from(9);
        ports.replace_snapshot(newer);
        let view = ViewId::from_bytes([9; 16]);

        let spellcheck = block_on(executor.clone().execute_editor_effect(
            EditorEffect::SetSpellcheckDecorations {
                view,
                decorations: vec![SpellingDecoration::new("ParchMint", FindMatch::new(0, 9))],
            },
        ));
        assert!(matches!(
            spellcheck,
            Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::SetSpellcheckDecorations { view: actual, .. }
            )) if actual == view
        ));

        let restore_focus =
            block_on(executor.execute_editor_effect(EditorEffect::RestoreEditorFocus { view }));
        assert_eq!(
            restore_focus,
            Ok(EditorEffectCompletion::Intent(
                EditorRuntimeIntent::RestoreFocus { view }
            ))
        );
    }

    #[test]
    fn stale_session_is_rejected_before_any_action() {
        let (snapshot, node, _, _) = fixture();
        let (executor, ports) = executor(snapshot);
        ports.retire();

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::CommitNodeTitle {
                node_id: stable_id_string(node.as_bytes()),
                title: "Changed".to_owned(),
            }),
        );

        assert_eq!(
            result,
            Err(ProjectRuntimeError::StaleSession {
                session_id: 7,
                generation: 3,
            })
        );
    }

    #[test]
    fn unchanged_field_submission_does_not_execute_a_project_command() {
        let (snapshot, node, _, _) = fixture();
        let before = snapshot.project.clone();
        let title = before.nodes.get(node).unwrap().title.clone();
        let synopsis = before.nodes.get(node).unwrap().synopsis.clone();
        let (executor, ports) = executor(snapshot);
        for effect in [
            ProjectEffect::CommitNodeTitle {
                node_id: stable_id_string(node.as_bytes()),
                title,
            },
            ProjectEffect::CommitSynopsis {
                node_id: stable_id_string(node.as_bytes()),
                synopsis,
            },
        ] {
            assert_eq!(
                block_on(executor.clone().execute_project_effect(effect)).unwrap(),
                ProjectEffectCompletion::Unchanged
            );
            assert_eq!(ports.snapshot.lock().unwrap().project, before);
        }
    }

    #[test]
    fn mutation_returns_requeried_authoritative_snapshot() {
        let (snapshot, node, _, _) = fixture();
        let (executor, _) = executor(snapshot);

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::CommitNodeTitle {
                node_id: stable_id_string(node.as_bytes()),
                title: "Authoritative Title".to_owned(),
            }),
        )
        .expect("rename succeeds");
        let ProjectEffectCompletion::RefreshedSnapshot(snapshot) = result else {
            panic!("mutation must return a refreshed snapshot");
        };

        assert_eq!(
            snapshot
                .project
                .nodes
                .get(node)
                .map(|node| node.title.as_str()),
            Some("Authoritative Title")
        );
        assert_eq!(snapshot.project.revision, ProjectRevision::from(1));
    }

    #[test]
    fn project_undo_and_redo_refresh_the_authoritative_snapshot() {
        let (snapshot, _, _, _) = fixture();
        let (executor, ports) = executor(snapshot);

        assert!(matches!(
            block_on(
                executor
                    .clone()
                    .execute_project_effect(ProjectEffect::UndoProject)
            ),
            Ok(ProjectEffectCompletion::RefreshedSnapshot(_))
        ));
        assert_eq!(
            *ports
                .project_undo_calls
                .lock()
                .expect("project undo calls mutex poisoned"),
            1
        );

        assert!(matches!(
            block_on(executor.execute_project_effect(ProjectEffect::RedoProject)),
            Ok(ProjectEffectCompletion::RefreshedSnapshot(_))
        ));
        assert_eq!(
            *ports
                .project_redo_calls
                .lock()
                .expect("project redo calls mutex poisoned"),
            1
        );
    }

    #[test]
    fn concurrent_synopsis_executors_leave_the_later_captured_snapshot_stale() {
        let (snapshot, node, _, _) = fixture();
        let (executor, _) = executor(snapshot);
        let node_id = stable_id_string(node.as_bytes());

        let first = block_on(executor.clone().execute_project_effect(
            ProjectEffect::CommitSynopsis {
                node_id: node_id.clone(),
                synopsis: "a".to_owned(),
            },
        ));
        assert!(matches!(
            first,
            Ok(ProjectEffectCompletion::RefreshedSnapshot(_))
        ));

        // This is the completion shape produced when native Task::batch
        // launches two keystrokes from one executor snapshot. The second
        // clone cannot safely write after the first mutation advances the
        // project revision; native must serialize it through a refreshed
        // executor instead.
        let second = block_on(
            executor.execute_project_effect(ProjectEffect::CommitSynopsis {
                node_id,
                synopsis: "ab".to_owned(),
            }),
        );
        assert!(matches!(
            second,
            Err(ProjectRuntimeError::StaleSnapshot { .. })
        ));
    }

    #[test]
    fn generated_node_ids_are_deterministic_and_skip_snapshot_collisions() {
        let (snapshot, _, _, _) = fixture();
        let first = generated_node_id(&snapshot, 4);
        assert_eq!(first, generated_node_id(&snapshot, 4));

        let mut collided = snapshot;
        collided
            .project
            .nodes
            .try_insert_group(first, NodeId::manuscript_root(), usize::MAX, "Collision")
            .expect("candidate can be reserved in the collision fixture");

        assert_ne!(first, generated_node_id(&collided, 4));
    }

    #[test]
    fn group_creation_uses_the_same_workflow_snapshot_as_document_creation() {
        let (snapshot, _, _, _) = fixture();
        let (executor, _) = executor(snapshot);

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::CreateHierarchy {
                parent_id: stable_id_string(NodeId::manuscript_root().as_bytes()),
                kind: HierarchyItemKind::Group,
                title: "New Group".into(),
            }),
        );

        let Ok(ProjectEffectCompletion::WorkflowSnapshot(created)) = result else {
            panic!("group creation must return the durable workflow snapshot");
        };
        assert!(created.project.nodes.iter().any(|(_, node)| {
            node.title == "New Group" && matches!(node.kind, NodeKind::Group)
        }));
    }

    #[test]
    fn mixed_sibling_moves_preserve_order_before_and_after_a_group() {
        let (mut snapshot, first, _, _) = fixture();
        let group = NodeId::from_bytes([70; 16]);
        let second = NodeId::from_bytes([71; 16]);
        let root = NodeId::manuscript_root();
        snapshot
            .project
            .nodes
            .try_insert_group(group, root, 1, "Act")
            .unwrap();
        snapshot
            .project
            .nodes
            .try_insert_document(second, DocumentId::from_bytes([72; 16]), root, 2, "Second")
            .unwrap();
        for (nodes, destination, expected) in [
            (
                vec![first, second],
                DragDestination::AfterSibling(stable_id_string(group.as_bytes())),
                vec![group, first, second],
            ),
            (
                vec![second],
                DragDestination::BeforeSibling(stable_id_string(group.as_bytes())),
                vec![second, group, first],
            ),
        ] {
            let resolvers = StableIdResolvers::from_snapshot(&snapshot);
            for command in plan_moves(&snapshot, &resolvers, nodes, destination).unwrap() {
                snapshot.project =
                    apply_project_command(&snapshot.project, snapshot.project.revision, command)
                        .unwrap()
                        .project;
            }
            assert_eq!(snapshot.project.nodes.children(root), expected);
        }
    }

    #[test]
    fn document_creation_uses_the_atomic_project_workflow() {
        let (snapshot, _, _, _) = fixture();
        let (executor, ports) = executor(snapshot);

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::CreateHierarchy {
                parent_id: stable_id_string(NodeId::manuscript_root().as_bytes()),
                kind: HierarchyItemKind::Document,
                title: "Untitled".into(),
            }),
        );

        let Ok(ProjectEffectCompletion::WorkflowSnapshot(created)) = result else {
            panic!("document creation must return the durable workflow snapshot");
        };
        assert_eq!(created.documents.len(), 2);
        assert!(
            created
                .documents
                .iter()
                .any(|document| document.body == "<p></p>")
        );
        assert_eq!(
            ports
                .snapshot
                .lock()
                .expect("snapshot mutex poisoned")
                .project
                .nodes
                .children(NodeId::manuscript_root())
                .len(),
            2
        );
    }

    #[test]
    fn original_research_retry_uses_the_same_identities_and_selected_source() {
        let (snapshot, _, _, _) = fixture();
        let (executor, ports) = executor(snapshot);
        let effect = ProjectEffect::ImportResearch {
            nonce: [42; 16],
            parent_id: stable_id_string(NodeId::research_root().as_bytes()),
            title: "Archive".into(),
            question: "Question".into(),
            answer: "Do not rewrite this source".into(),
            sources: vec![parchmint_assistant_api::WebCitation {
                title: "Archive".into(),
                url: "https://example.com/archive.pdf".into(),
                start_index: None,
                end_index: None,
            }],
            form: crate::ResearchImportForm::Original,
            retrieved_at: 1,
        };
        block_on(executor.clone().execute_project_effect(effect.clone())).unwrap();
        block_on(executor.execute_project_effect(effect)).unwrap();
        let requests = ports.original_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1]);
        assert_eq!(requests[0].source_url, "https://example.com/archive.pdf");
        assert!(!requests[0].body.contains("Do not rewrite this source"));
        assert!(requests[0].body.contains("Original source stored"));
    }

    #[test]
    fn unsupported_search_effect_has_typed_category_and_is_not_success() {
        let (snapshot, _, _, _) = fixture();
        let (executor, _) = executor(snapshot);

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::SearchProject {
                query: "anything".to_owned(),
                case_sensitive: false,
                whole_word: false,
                generation: 1,
            }),
        );

        assert_eq!(
            result,
            Err(ProjectRuntimeError::Unsupported(UnsupportedEffect {
                category: UnsupportedCategory::Search,
                missing_boundary: "generation-scoped SearchIndex completion feed",
            }))
        );
    }

    #[test]
    fn cut_paste_moves_through_the_durable_workflow_and_returns_refresh() {
        let (snapshot, node, _, _) = fixture();
        let (executor, ports) = executor(snapshot);
        let node_id = stable_id_string(node.as_bytes());
        let research = stable_id_string(NodeId::research_root().as_bytes());

        let result = block_on(
            executor.execute_project_effect(ProjectEffect::PasteCutSubtrees {
                node_ids: vec![node_id],
                destination: DragDestination::IntoGroup(research),
            }),
        )
        .expect("valid cut paste succeeds");

        assert!(matches!(
            result,
            ProjectEffectCompletion::TreePaste {
                kind: TreeClipboardKind::Cut,
                ..
            }
        ));
        assert_eq!(
            ports.snapshot.lock().unwrap().project.nodes.parent(node),
            Some(NodeId::research_root())
        );
    }

    #[test]
    fn copy_paste_forwards_a_mixed_multi_root_forest_to_one_workflow() {
        let (mut snapshot, document_node, _, _) = fixture();
        let group = NodeId::from_bytes([8; 16]);
        snapshot
            .project
            .nodes
            .try_insert_group(group, NodeId::manuscript_root(), 1, "Notes")
            .unwrap();
        let (executor, ports) = executor(snapshot);

        let result = block_on(executor.execute_project_effect(
            ProjectEffect::PasteCopiedSubtrees {
                node_ids: vec![
                    stable_id_string(document_node.as_bytes()),
                    stable_id_string(group.as_bytes()),
                ],
                destination: DragDestination::IntoGroup(stable_id_string(
                    NodeId::research_root().as_bytes(),
                )),
            },
        ))
        .expect("mixed copy paste reaches the workflow");

        let ProjectEffectCompletion::TreePaste {
            kind: TreeClipboardKind::Copy,
            created_roots,
            ..
        } = result
        else {
            panic!("copy paste must return created roots");
        };
        assert_eq!(
            created_roots,
            [
                stable_id_string(document_node.as_bytes()),
                stable_id_string(group.as_bytes()),
            ]
        );
        let requests = ports.duplicate_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].sources, [document_node, group]);
        assert_eq!(requests[0].parent, NodeId::research_root());
    }

    #[test]
    fn invalid_and_stale_cut_pastes_fail_before_the_move_workflow() {
        let (snapshot, node, _, _) = fixture();
        let node_id = stable_id_string(node.as_bytes());
        let (invalid_executor, ports) = executor(snapshot.clone());
        let invalid = block_on(invalid_executor.execute_project_effect(
            ProjectEffect::PasteCutSubtrees {
                node_ids: vec![node_id.clone()],
                destination: DragDestination::IntoGroup(node_id.clone()),
            },
        ));
        assert!(invalid.is_err());
        assert_eq!(ports.snapshot.lock().unwrap().project, snapshot.project);

        let (stale_executor, stale_ports) = executor(snapshot);
        stale_ports.retire();
        assert!(matches!(
            block_on(
                stale_executor.execute_project_effect(ProjectEffect::PasteCutSubtrees {
                    node_ids: vec![node_id],
                    destination: DragDestination::IntoGroup(stable_id_string(
                        NodeId::research_root().as_bytes()
                    )),
                })
            ),
            Err(ProjectRuntimeError::StaleSession { .. })
        ));
    }
}
