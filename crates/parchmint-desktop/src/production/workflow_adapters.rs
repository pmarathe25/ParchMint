use super::dependencies::*;
use super::project_session::{CanonicalDocumentLoader, ControlledHistory, ControlledSearch};
use super::*;

pub(super) struct ControlledExporter {
    pub(super) inner: HtmlExporter,
    pub(super) controls: ProductionControls,
}

impl Exporter for ControlledExporter {
    fn plan(
        &self,
        request: ExportRequest,
        project: &ExportProjectSnapshot,
    ) -> Result<ExportPlan, ExportError> {
        if let Some(kind) = self.controls.take_fault(ProductionFaultPoint::Export) {
            self.controls
                .service_operation(ProductionFaultPoint::Export, "plan", false);
            return Err(export_fault("plan", kind));
        }
        let result = self.inner.plan(request, project);
        self.controls
            .service_operation(ProductionFaultPoint::Export, "plan", result.is_ok());
        result
    }

    fn validate(&self, plan: &ExportPlan) -> ExportValidationReport {
        self.inner.validate(plan)
    }

    fn export(
        &self,
        plan: ExportPlan,
        sink: Box<dyn ExportSink>,
        handle: ExportHandle,
        progress: Arc<dyn ExportProgressSink>,
    ) -> Result<parchmint_export_api::ExportCompletion, ExportError> {
        if let Some(kind) = self.controls.take_fault(ProductionFaultPoint::Export) {
            self.controls
                .service_operation(ProductionFaultPoint::Export, "write", false);
            return Err(export_fault("write", kind));
        }
        let result = self.inner.export(plan, sink, handle, progress);
        self.controls
            .service_operation(ProductionFaultPoint::Export, "write", result.is_ok());
        result
    }

    fn cancel(&self, handle: &ExportHandle) {
        self.inner.cancel(handle);
        self.controls
            .service_operation(ProductionFaultPoint::Export, "cancel", true);
    }
}

pub(super) struct ProductionProjectQuery {
    pub(super) commands: Arc<NativeProjectCommandDispatcher>,
    pub(super) documents: Arc<NativeDocumentStateOwner>,
    pub(super) persistence: Arc<ProjectPersistenceCoordinator>,
    pub(super) persisted_summaries: BTreeMap<DocumentId, CanonicalDocumentSummary>,
    pub(super) document_loader: Arc<CanonicalDocumentLoader>,
    pub(super) search: Arc<ControlledSearch>,
    pub(super) word_counts: Mutex<RevisionWordCountCache>,
}

#[derive(Default)]
pub(super) struct RevisionWordCountCache {
    entries: BTreeMap<DocumentId, (EditorRevision, DocumentWordCount)>,
}

impl RevisionWordCountCache {
    fn get_or_compute(
        &mut self,
        document: DocumentId,
        revision: EditorRevision,
        compute: impl FnOnce() -> DocumentWordCount,
    ) -> DocumentWordCount {
        if let Some((cached_revision, count)) = self.entries.get(&document)
            && *cached_revision == revision
        {
            return *count;
        }
        let count = compute();
        self.entries.insert(document, (revision, count));
        count
    }

    fn retain(&mut self, documents: &BTreeMap<DocumentId, EditorRevision>) {
        self.entries.retain(|document, (revision, _)| {
            documents
                .get(document)
                .is_some_and(|current| current == revision)
        });
    }
}

impl ProductionProjectQuery {
    fn register_recovery_bases(
        &self,
        documents: &[DocumentSnapshot],
    ) -> Result<(), ProjectQueryError> {
        for document in documents {
            if let Some(hash) = self.document_loader.recovery_hash(document.document_id) {
                let revision = self
                    .document_loader
                    .hydrated_summary(document.document_id)
                    .map_or(document.revision, |summary| {
                        parchmint_editor_api::EditorRevision::from(summary.revision)
                    });
                self.persistence
                    .register_loaded_document_base(document.document_id, revision, hash)
                    .map_err(map_project_query_error)?;
            }
        }
        Ok(())
    }
}

impl ProjectSnapshotQuery for ProductionProjectQuery {
    fn snapshot(&self) -> Result<UiProjectSnapshot, ProjectQueryError> {
        // The dispatcher captures tree and document state under one operation
        // boundary. Reading them separately can otherwise combine a new tree
        // with an older document catalog while a command is completing.
        let authored = self
            .commands
            .authored_snapshot()
            .map_err(map_project_query_error)?;
        let project = authored.project;
        let documents = authored.documents;
        self.register_recovery_bases(&documents)?;
        let loaded = documents
            .iter()
            .map(|document| (document.document_id, document))
            .collect::<BTreeMap<_, _>>();
        let live_loaded_revisions = loaded
            .iter()
            .map(|(id, document)| (*id, document.revision))
            .collect::<BTreeMap<_, _>>();
        let mut word_counts = self.word_counts.lock().expect("word count cache lock");
        word_counts.retain(&live_loaded_revisions);
        let document_summaries = authored
            .document_summaries
            .into_iter()
            .map(|summary| {
                let persisted = self
                    .persisted_summaries
                    .get(&summary.document_id)
                    .cloned()
                    .or_else(|| self.document_loader.hydrated_summary(summary.document_id));
                let loaded = loaded.get(&summary.document_id);
                DocumentSummary {
                    document_id: summary.document_id,
                    revision: summary.revision,
                    visibility: summary.visibility,
                    content_hash: loaded
                        .is_none()
                        .then(|| {
                            persisted
                                .as_ref()
                                .map(|summary| *summary.content_hash.as_bytes())
                        })
                        .flatten(),
                    word_count: loaded.map_or_else(
                        || {
                            persisted
                                .as_ref()
                                .map_or(DocumentWordCount::Pending, |summary| {
                                    DocumentWordCount::Known(summary.word_count)
                                })
                        },
                        |document| {
                            word_counts.get_or_compute(
                                document.document_id,
                                document.revision,
                                || {
                                    ProjectFormatCodec::default()
                                        .decode_document(document.body.as_bytes())
                                        .map_or(DocumentWordCount::Pending, |document| {
                                            DocumentWordCount::Known(document.word_count())
                                        })
                                },
                            )
                        },
                    ),
                }
            })
            .collect();
        Ok(UiProjectSnapshot {
            project,
            document_summaries,
            documents,
            styles_css: self
                .persistence
                .canonical_text("styles.css")
                .map_err(map_project_query_error)?
                .unwrap_or_default(),
        })
    }

    fn load_document(&self, document: DocumentId) -> Result<DocumentSnapshot, ProjectQueryError> {
        let snapshot = self.documents.snapshot(document).map_err(|error| {
            let revision = self
                .documents
                .summaries()
                .ok()
                .and_then(|summaries| {
                    summaries
                        .into_iter()
                        .find(|summary| summary.document_id == document)
                })
                .map(|summary| RevisionId::from(summary.revision.value()))
                .unwrap_or_default();
            let _ = self.search.delete_document(document, revision);
            map_project_query_error(error)
        })?;
        self.register_recovery_bases(std::slice::from_ref(&snapshot))?;
        Ok(snapshot)
    }

    fn snapshot_with_documents(&self) -> Result<UiProjectSnapshot, ProjectQueryError> {
        let mut snapshot = self.snapshot()?;
        snapshot.documents = self
            .documents
            .snapshots()
            .map_err(map_project_query_error)?;
        self.register_recovery_bases(&snapshot.documents)?;
        Ok(snapshot)
    }

    fn research_original_bytes(
        &self,
        source_id: parchmint_domain::ResearchSourceId,
    ) -> Result<Vec<u8>, ProjectQueryError> {
        self.persistence
            .research_original_bytes(source_id)
            .map_err(map_project_query_error)
    }
}

#[cfg(test)]
mod word_count_cache_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn reuses_counts_at_same_revision_and_recomputes_after_revision_change() {
        let document = DocumentId::from_bytes([7; 16]);
        let mut cache = RevisionWordCountCache::default();
        let calls = Cell::new(0);
        let first_revision = EditorRevision::from(1);
        let changed_revision = EditorRevision::from(2);

        let first = cache.get_or_compute(document, first_revision, || {
            calls.set(calls.get() + 1);
            DocumentWordCount::Known(3)
        });
        let repeated = cache.get_or_compute(document, first_revision, || {
            calls.set(calls.get() + 1);
            DocumentWordCount::Known(99)
        });
        assert_eq!(first, DocumentWordCount::Known(3));
        assert_eq!(repeated, first);
        assert_eq!(calls.get(), 1);

        let changed = cache.get_or_compute(document, changed_revision, || {
            calls.set(calls.get() + 1);
            DocumentWordCount::Known(4)
        });
        assert_eq!(changed, DocumentWordCount::Known(4));
        assert_eq!(calls.get(), 2);
    }
}

fn map_project_query_error(error: impl std::fmt::Display) -> ProjectQueryError {
    ProjectQueryError::new(error.to_string())
}

pub(super) struct ProductionSaveStatus {
    pub(super) save: Arc<ProjectSaveCoordinator>,
}

impl ProjectSaveStatus for ProductionSaveStatus {
    fn status(&self) -> SaveStatusSnapshot {
        self.save.status()
    }
}

pub(super) struct SearchRefreshingCommands {
    pub(super) inner: Arc<NativeProjectCommandDispatcher>,
    pub(super) search: Arc<ControlledSearch>,
}

impl parchmint_application::ProjectCommandDispatcher for SearchRefreshingCommands {
    fn execute(
        &self,
        command: ProjectCommand,
    ) -> parchmint_application::AppFuture<
        '_,
        Result<
            parchmint_application::ProjectCommandResult,
            parchmint_application::ApplicationError,
        >,
    > {
        Box::pin(async move {
            let result = parchmint_application::ProjectCommandDispatcher::execute(
                self.inner.as_ref(),
                command,
            )
            .await;
            if result.is_ok() {
                let _ = self.search.refresh_live();
            }
            result
        })
    }

    fn undo(
        &self,
    ) -> parchmint_application::AppFuture<
        '_,
        Result<
            parchmint_application::ProjectCommandResult,
            parchmint_application::ApplicationError,
        >,
    > {
        Box::pin(async move {
            let result =
                parchmint_application::ProjectCommandDispatcher::undo(self.inner.as_ref()).await;
            if result.is_ok() {
                let _ = self.search.refresh_live();
            }
            result
        })
    }

    fn redo(
        &self,
    ) -> parchmint_application::AppFuture<
        '_,
        Result<
            parchmint_application::ProjectCommandResult,
            parchmint_application::ApplicationError,
        >,
    > {
        Box::pin(async move {
            let result =
                parchmint_application::ProjectCommandDispatcher::redo(self.inner.as_ref()).await;
            if result.is_ok() {
                let _ = self.search.refresh_live();
            }
            result
        })
    }

    fn undo_state(&self) -> parchmint_application::ProjectUndoState {
        parchmint_application::ProjectCommandDispatcher::undo_state(self.inner.as_ref())
    }

    fn reset_undo(&self, reason: parchmint_application::UndoResetReason) {
        parchmint_application::ProjectCommandDispatcher::reset_undo(self.inner.as_ref(), reason);
    }
}

impl parchmint_application::GlobalReplacement for SearchRefreshingCommands {
    fn preview(
        &self,
        selection: parchmint_application::ReplacementSelection,
    ) -> parchmint_application::AppFuture<
        '_,
        Result<parchmint_application::ReplacementPreview, parchmint_application::ApplicationError>,
    > {
        parchmint_application::GlobalReplacement::preview(self.inner.as_ref(), selection)
    }

    fn apply(
        &self,
        selection: parchmint_application::ReplacementSelection,
    ) -> parchmint_application::AppFuture<
        '_,
        Result<
            parchmint_application::ProjectCommandResult,
            parchmint_application::ApplicationError,
        >,
    > {
        Box::pin(async move {
            let result =
                parchmint_application::GlobalReplacement::apply(self.inner.as_ref(), selection)
                    .await;
            if result.is_ok() {
                let _ = self.search.refresh_live();
            }
            result
        })
    }
}

pub(super) struct SearchRefreshingPersistence {
    pub(super) inner: Arc<ProjectPersistenceCoordinator>,
    pub(super) search: Arc<ControlledSearch>,
}

impl ProjectPersistencePort for SearchRefreshingPersistence {
    fn persist_editor_projection(
        &self,
        projection: parchmint_ui_api::CanonicalProjection,
    ) -> Result<parchmint_ui_api::DurableProjectionAck, parchmint_ui_api::ProjectPersistenceError>
    {
        let result = self.inner.persist_editor_projection(projection);
        if result.is_ok() {
            let _ = self.search.refresh_live();
        }
        result
    }

    fn request_save(
        &self,
        kind: parchmint_ui_api::ProjectSaveKind,
    ) -> Result<
        (
            parchmint_ui_api::ProjectSaveHandle,
            parchmint_ui_api::ProjectPersistenceRevision,
        ),
        parchmint_ui_api::ProjectPersistenceError,
    > {
        self.inner.request_save(kind)
    }

    fn request_save_if_changed(
        &self,
        kind: parchmint_ui_api::ProjectSaveKind,
    ) -> Result<
        Option<(
            parchmint_ui_api::ProjectSaveHandle,
            parchmint_ui_api::ProjectPersistenceRevision,
        )>,
        parchmint_ui_api::ProjectPersistenceError,
    > {
        self.inner.request_save_if_changed(kind)
    }

    fn await_save(
        &self,
        handle: parchmint_ui_api::ProjectSaveHandle,
    ) -> Result<parchmint_ui_api::SavedProjectRevision, parchmint_ui_api::ProjectPersistenceError>
    {
        let result = self.inner.await_save(handle);
        if result.is_ok() {
            let _ = self.search.refresh_live();
        }
        result
    }

    fn status(&self) -> parchmint_ui_api::ProjectPersistenceStatus {
        self.inner.status()
    }

    fn reconcile_recovery(
        &self,
    ) -> Result<parchmint_ui_api::ProjectRecoveryState, parchmint_ui_api::ProjectPersistenceError>
    {
        self.inner.reconcile_recovery()
    }

    fn accept_recovery(
        &self,
        acceptance: parchmint_ui_api::ProjectRecoveryAcceptance,
    ) -> Result<parchmint_ui_api::ProjectRecoveryState, parchmint_ui_api::ProjectPersistenceError>
    {
        let result = self.inner.accept_recovery(acceptance);
        if result.is_ok() {
            let _ = self.search.refresh_live();
        }
        result
    }

    fn discard_recovery(
        &self,
        acceptance: parchmint_ui_api::ProjectRecoveryAcceptance,
    ) -> Result<parchmint_ui_api::ProjectRecoveryState, parchmint_ui_api::ProjectPersistenceError>
    {
        self.inner.discard_recovery(acceptance)
    }
}

pub(super) struct ProductionProjectWorkflows {
    pub(super) project_root: PathBuf,
    pub(super) history: Arc<ControlledHistory>,
    pub(super) persistence: Arc<ProjectPersistenceCoordinator>,
    pub(super) query: Arc<ProductionProjectQuery>,
    pub(super) exporter: Arc<ControlledExporter>,
    pub(super) search: Arc<ControlledSearch>,
    pub(super) artifacts: Mutex<BTreeMap<ExportArtifactToken, PathBuf>>,
    pub(super) next_artifact: AtomicU64,
    pub(super) active_export: Mutex<Option<ActiveExportOperation>>,
    pub(super) next_export_operation: AtomicU64,
}

#[derive(Clone)]
pub(super) struct ActiveExportOperation {
    token: ExportOperationToken,
    handle: ExportHandle,
    progress: Arc<dyn ExportProgressSink>,
}

impl ProjectWorkflowPort for ProductionProjectWorkflows {
    fn set_continuity_decision(
        &self,
        record: parchmint_domain::ContinuityDecisionRecord,
        expected: Option<parchmint_domain::ContinuityDecisionRecord>,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let saved = self
            .persistence
            .set_continuity_decision(record, expected)
            .map_err(map_project_workflow_error)?;
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: saved.checkpoint,
        })
    }

    fn save_research_original(
        &self,
        source_id: parchmint_domain::ResearchSourceId,
        destination: parchmint_platform_api::UntrustedPathSelection,
    ) -> Result<(), ProjectQueryError> {
        let bytes = self
            .persistence
            .research_original_bytes(source_id)
            .map_err(map_project_workflow_error)?;
        save_original_copy(&self.project_root, destination.as_path(), &bytes)
    }
    fn fetch_research_original(
        &self,
        request: parchmint_ui_api::FetchResearchOriginalWorkflow,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let current = self.query.snapshot()?;
        if current.project.nodes.section(request.document.parent)
            != Some(parchmint_domain::ProjectSection::Research)
            || !current
                .project
                .nodes
                .get(request.document.parent)
                .is_some_and(|node| node.kind.can_have_children())
        {
            return Err(ProjectQueryError::not_started(
                "Choose a Research destination before importing.",
            ));
        }
        let saved = if current
            .project
            .research_originals
            .contains_key(&request.source_id)
        {
            self.persistence
                .retry_research_original(request.source_id, &request.document, &request.body)
                .map_err(map_project_workflow_error)?
        } else {
            if current.project.nodes.contains(request.document.node)
                || current.project.nodes.iter().any(|(_, node)| {
                    node.kind == parchmint_domain::NodeKind::Document(request.document.document)
                })
            {
                return Err(ProjectQueryError::not_started(
                    "The Research import identity is already in use.",
                ));
            }
            parchmint_project_format::ProjectFormatCodec::default()
                .decode_document(request.body.as_bytes())
                .map_err(|_| ProjectQueryError::not_started("The Research document is invalid."))?;
            let source = parchmint_assistant_http::fetch_research_original(
                &request.source_url,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .map_err(|error| ProjectQueryError::not_started(error.to_string()))?;
            let retrieved_at_unix_seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let original = parchmint_domain::ResearchOriginal {
                document: request.document.document,
                filename: source.filename,
                media_type: source.media_type,
                source_url: Some(source.final_url),
                retrieved_at_unix_seconds,
                byte_length: source.bytes.len() as u64,
                sha256: *parchmint_project_format::ContentHash::of_bytes(&source.bytes).as_bytes(),
            };
            self.persistence
                .create_research_original(parchmint_application::CreateResearchOriginalWorkflow {
                    document: request.document,
                    body: request.body,
                    source_id: request.source_id,
                    original,
                    bytes: source.bytes,
                })
                .map_err(map_project_workflow_error)?
        };
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: saved.revision.checkpoint,
        })
    }

    fn create_research_document(
        &self,
        request: parchmint_ui_api::CreateResearchDocumentWorkflow,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let saved = self
            .persistence
            .create_research_document(request)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: saved.revision.checkpoint,
        })
    }
    fn create_document(
        &self,
        request: CreateDocumentWorkflow,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let saved = self
            .persistence
            .create_document(request)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: saved.revision.checkpoint,
        })
    }

    fn restore_checkpoint(
        &self,
        checkpoint: parchmint_domain::CheckpointId,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let plan = self
            .history
            .restore(checkpoint)
            .map_err(|error| ProjectQueryError::new(error.to_string()))?;
        let restored = self
            .persistence
            .restore_history(plan)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: restored.revision.checkpoint,
        })
    }

    fn create_named_snapshot(
        &self,
        name: String,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let saved = self
            .persistence
            .create_named_snapshot(name)
            .map_err(map_project_workflow_error)?;
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: saved.checkpoint,
        })
    }

    fn restore_document_checkpoint(
        &self,
        checkpoint: parchmint_domain::CheckpointId,
        document: parchmint_domain::DocumentId,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let plan = self
            .history
            .restore(checkpoint)
            .map_err(|error| ProjectQueryError::new(error.to_string()))?;
        let restored = self
            .persistence
            .restore_document_history(document, plan)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: restored.revision.checkpoint,
        })
    }

    fn delete_subtrees(
        &self,
        request: parchmint_ui_api::DeleteSubtreesWorkflow,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let deleted = self
            .persistence
            .delete_subtrees(request)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: deleted.revision.checkpoint,
        })
    }

    fn restore_deleted_subtree(
        &self,
        node: parchmint_domain::NodeId,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let snapshot = self.query.snapshot()?;
        let checkpoint = snapshot
            .project
            .deleted
            .get(&node)
            .and_then(|tombstone| tombstone.restoring_checkpoint)
            .ok_or_else(|| ProjectQueryError::new("deleted item is no longer recoverable"))?;
        let plan = self
            .history
            .restore(checkpoint)
            .map_err(|error| ProjectQueryError::new(error.to_string()))?;
        let restored = self
            .persistence
            .restore_deleted_subtree(node, plan)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: restored.checkpoint,
        })
    }

    fn move_nodes(
        &self,
        request: MoveNodesWorkflow,
    ) -> Result<ProjectWorkflowSnapshot, ProjectQueryError> {
        let saved = self
            .persistence
            .move_nodes(request)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectWorkflowSnapshot {
            snapshot: self.query.snapshot()?,
            checkpoint: saved.checkpoint,
        })
    }

    fn duplicate_subtrees(
        &self,
        request: DuplicateSubtreesWorkflow,
    ) -> Result<ProjectDuplicateWorkflowSnapshot, ProjectQueryError> {
        let duplicated = self
            .persistence
            .duplicate_subtrees(request)
            .map_err(map_project_workflow_error)?;
        self.refresh_search();
        Ok(ProjectDuplicateWorkflowSnapshot {
            workflow: ProjectWorkflowSnapshot {
                snapshot: self.query.snapshot()?,
                checkpoint: duplicated.revision.checkpoint,
            },
            created_roots: duplicated.created_roots,
            node_ids: duplicated.node_ids,
            document_ids: duplicated.document_ids,
        })
    }
}

impl ProjectExportPort for ProductionProjectWorkflows {
    fn begin_export(
        &self,
        progress: Arc<dyn ExportProgressSink>,
    ) -> Result<ExportOperationToken, ProjectQueryError> {
        let token = ExportOperationToken::from_raw(
            self.next_export_operation.fetch_add(1, Ordering::Relaxed),
        );
        let operation = ActiveExportOperation {
            token,
            handle: ExportHandle::new(),
            progress,
        };
        let replaced = self
            .active_export
            .lock()
            .map_err(|_| ProjectQueryError::new("export operation registry is unavailable"))?
            .replace(operation);
        if let Some(replaced) = replaced {
            let _ = replaced.handle.cancel();
        }
        Ok(token)
    }

    fn export_to_path(
        &self,
        operation: ExportOperationToken,
        selection: parchmint_platform_api::UntrustedPathSelection,
        options: ExportRunOptions,
    ) -> Result<ExportOutcome, ProjectQueryError> {
        let active = self.active_export(operation)?;
        active.progress.report(ExportProgress::Planning);
        let result = (|| {
            if active.handle.status() == parchmint_export_api::ExportStatus::Cancelled {
                return Ok(ExportOutcome::Cancelled);
            }
            let snapshot = self.query.snapshot_with_documents()?;
            let project = export_snapshot(&snapshot)?;
            let (sink, output_name, completed_path) =
                NativeExportSink::acquire(selection.as_path()).map_err(map_export_error)?;
            let request = ExportRequest::new(output_name.clone(), options);
            let plan = self.exporter.plan(request, &project).map_err(|error| {
                active.handle.fail();
                map_export_error(error)
            })?;
            let report = self.exporter.validate(&plan);
            if !report.is_valid() {
                active.handle.fail();
                return Err(map_export_error(ExportError::Validation(report)));
            }
            match self.exporter.export(
                plan,
                Box::new(sink),
                active.handle.clone(),
                Arc::clone(&active.progress),
            ) {
                Ok(_) => {}
                Err(ExportError::Cancelled) => return Ok(ExportOutcome::Cancelled),
                Err(error) => return Err(map_export_error(error)),
            }
            if !self.export_is_active(operation)? {
                return Err(ProjectQueryError::new("export operation is stale"));
            }
            let artifact =
                ExportArtifactToken::from_raw(self.next_artifact.fetch_add(1, Ordering::Relaxed));
            self.artifacts
                .lock()
                .map_err(|_| ProjectQueryError::new("export artifact registry is unavailable"))?
                .insert(artifact, completed_path);
            Ok(ExportOutcome::Completed(ExportArtifact {
                token: artifact,
                display_name: output_name,
            }))
        })();
        self.clear_export_if_active(operation)?;
        result
    }

    fn cancel_export(
        &self,
        operation: ExportOperationToken,
    ) -> Result<CancelOutcome, ProjectQueryError> {
        let active = self.active_export(operation)?;
        Ok(active.handle.cancel())
    }

    fn act_on_artifact(
        &self,
        artifact: ExportArtifactToken,
        action: ExportArtifactAction,
    ) -> Result<(), ProjectQueryError> {
        let path = self
            .artifacts
            .lock()
            .map_err(|_| ProjectQueryError::new("export artifact registry is unavailable"))?
            .get(&artifact)
            .cloned()
            .ok_or_else(|| ProjectQueryError::new("export artifact token is unknown"))?;
        open_export_artifact(&path, action)
    }
}

impl ProductionProjectWorkflows {
    fn refresh_search(&self) {
        let _ = self.search.refresh_live();
    }

    fn active_export(
        &self,
        token: ExportOperationToken,
    ) -> Result<ActiveExportOperation, ProjectQueryError> {
        self.active_export
            .lock()
            .map_err(|_| ProjectQueryError::new("export operation registry is unavailable"))?
            .as_ref()
            .filter(|active| active.token == token)
            .cloned()
            .ok_or_else(|| ProjectQueryError::new("export operation is stale"))
    }

    fn export_is_active(&self, token: ExportOperationToken) -> Result<bool, ProjectQueryError> {
        Ok(self
            .active_export
            .lock()
            .map_err(|_| ProjectQueryError::new("export operation registry is unavailable"))?
            .as_ref()
            .is_some_and(|active| active.token == token))
    }

    fn clear_export_if_active(&self, token: ExportOperationToken) -> Result<(), ProjectQueryError> {
        let mut active = self
            .active_export
            .lock()
            .map_err(|_| ProjectQueryError::new("export operation registry is unavailable"))?;
        if active.as_ref().is_some_and(|active| active.token == token) {
            *active = None;
        }
        Ok(())
    }
}

fn map_project_workflow_error(error: impl std::fmt::Display) -> ProjectQueryError {
    ProjectQueryError::new(error.to_string())
}

fn map_export_error(error: ExportError) -> ProjectQueryError {
    ProjectQueryError::new(error.to_string())
}

fn save_original_copy(
    project_root: &Path,
    target: &Path,
    bytes: &[u8],
) -> Result<(), ProjectQueryError> {
    let parent = target
        .parent()
        .ok_or_else(|| ProjectQueryError::new("Choose a destination outside the project."))?;
    let parent = fs::canonicalize(parent)
        .map_err(|_| ProjectQueryError::new("Could not access the destination folder."))?;
    let root = fs::canonicalize(project_root)
        .map_err(|_| ProjectQueryError::new("Could not access the project."))?;
    if parent.starts_with(&root) {
        return Err(ProjectQueryError::new(
            "Choose a destination outside the project.",
        ));
    }
    let (mut sink, name, _) = NativeExportSink::acquire(target).map_err(map_export_error)?;
    let capability = parchmint_export_api::ExportTargetCapability::checked(&name)
        .map_err(|_| ProjectQueryError::new("The destination filename is invalid."))?;
    let result = sink
        .start(&capability)
        .and_then(|()| sink.write_chunk(bytes))
        .and_then(|()| sink.finish());
    if result.is_err() {
        sink.abort();
    }
    result.map_err(map_export_error)
}

pub(super) struct NativeExportSink {
    directory: ExportDirectory,
    #[cfg(test)]
    pub(super) temporary: PathBuf,
    temporary_name: String,
    file: Option<fs::File>,
    expected_name: String,
    started: bool,
}

impl NativeExportSink {
    pub(super) fn acquire(path: &Path) -> Result<(Self, String, PathBuf), ExportError> {
        if !path.is_absolute() {
            return Err(export_sink_error(
                "authorize",
                "target must be an absolute path",
            ));
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| export_sink_error("authorize", "target has no parent directory"))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| export_sink_error("authorize", "target filename is invalid"))?
            .to_owned();
        // The export planner accepts a portable name, never the OS path.
        parchmint_export_api::ExportTargetCapability::checked(&name)
            .map_err(|issue| ExportError::Validation(ExportValidationReport::from_issue(issue)))?;
        let directory = ExportDirectory::open(parent)
            .map_err(|error| export_sink_error("authorize", error.to_string()))?;
        if !directory
            .target_is_direct_regular_or_missing(&name)
            .map_err(|error| export_sink_error("authorize", error.to_string()))?
        {
            return Err(export_sink_error(
                "authorize",
                "existing target is not a direct regular file",
            ));
        }
        static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(1);
        let sequence = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let temporary_name = format!(
            ".{name}.parchmint-export-{}-{sequence}.tmp",
            std::process::id()
        );
        #[cfg(test)]
        let temporary = parent.join(&temporary_name);
        let file = directory
            .create_new(&temporary_name)
            .map_err(|error| export_sink_error("authorize", error.to_string()))?;
        Ok((
            Self {
                directory,
                #[cfg(test)]
                temporary,
                temporary_name,
                file: Some(file),
                expected_name: name.clone(),
                started: false,
            },
            name,
            path.to_path_buf(),
        ))
    }
}

impl ExportSink for NativeExportSink {
    fn start(
        &mut self,
        target: &parchmint_export_api::ExportTargetCapability,
    ) -> Result<(), ExportError> {
        if self.started || target.name().as_str() != self.expected_name {
            return Err(ExportError::InvalidState);
        }
        self.started = true;
        Ok(())
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), ExportError> {
        if !self.started {
            return Err(ExportError::InvalidState);
        }
        self.file
            .as_mut()
            .ok_or(ExportError::InvalidState)?
            .write_all(bytes)
            .map_err(|error| export_sink_error("write", error.to_string()))
    }

    fn finish(&mut self) -> Result<(), ExportError> {
        let mut file = self.file.take().ok_or(ExportError::InvalidState)?;
        file.flush()
            .and_then(|_| file.sync_all())
            .map_err(|error| export_sink_error("finish", error.to_string()))?;
        drop(file);
        self.directory
            .rename(&self.temporary_name, &self.expected_name)
            .map_err(|error| export_sink_error("finish", error.to_string()))
    }

    fn abort(&mut self) {
        drop(self.file.take());
        let _ = self.directory.remove_file(&self.temporary_name);
    }
}

impl Drop for NativeExportSink {
    fn drop(&mut self) {
        if self.file.is_some() {
            self.abort();
        }
    }
}

#[cfg(unix)]
struct ExportDirectory {
    path: PathBuf,
    handle: fs::File,
}

#[cfg(unix)]
impl ExportDirectory {
    fn open(path: &Path) -> std::io::Result<Self> {
        use rustix::fs::{Mode, OFlags};

        let handle = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(fs::File::from)
        .map_err(std::io::Error::from)?;
        let directory = Self {
            path: path.to_path_buf(),
            handle,
        };
        directory.verify()?;
        Ok(directory)
    }

    fn verify(&self) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let current = fs::symlink_metadata(&self.path)?;
        let retained = self.handle.metadata()?;
        if !current.is_dir()
            || current.file_type().is_symlink()
            || (current.dev(), current.ino()) != (retained.dev(), retained.ino())
        {
            return Err(changed_export_directory());
        }
        Ok(())
    }

    fn target_is_direct_regular_or_missing(&self, name: &str) -> std::io::Result<bool> {
        use rustix::fs::{AtFlags, FileType};

        self.verify()?;
        match rustix::fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile),
            Err(rustix::io::Errno::NOENT) => Ok(true),
            Err(error) => Err(std::io::Error::from(error)),
        }
    }

    fn create_new(&self, name: &str) -> std::io::Result<fs::File> {
        use rustix::fs::{Mode, OFlags};

        self.verify()?;
        rustix::fs::openat(
            &self.handle,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
        )
        .map(fs::File::from)
        .map_err(std::io::Error::from)
    }

    fn rename(&self, temporary: &str, target: &str) -> std::io::Result<()> {
        self.verify()?;
        rustix::fs::renameat(&self.handle, temporary, &self.handle, target)
            .map_err(std::io::Error::from)
    }

    fn remove_file(&self, name: &str) -> std::io::Result<()> {
        rustix::fs::unlinkat(&self.handle, name, rustix::fs::AtFlags::empty())
            .map_err(std::io::Error::from)
    }
}

#[cfg(windows)]
struct ExportDirectory {
    selected_path: PathBuf,
    path: PathBuf,
    guards: Vec<WindowsDirectoryGuard>,
}

#[cfg(windows)]
impl ExportDirectory {
    fn open(path: &Path) -> std::io::Result<Self> {
        windows_direct_directory(path)?;
        let canonical = fs::canonicalize(path)?;
        let mut components = canonical
            .ancestors()
            .filter(|component| !component.as_os_str().is_empty())
            .collect::<Vec<_>>();
        components.reverse();
        let guards = components
            .into_iter()
            .filter(|component| component.parent().is_some())
            .map(WindowsDirectoryGuard::open)
            .collect::<std::io::Result<Vec<_>>>()?;
        let directory = Self {
            selected_path: path.to_path_buf(),
            path: canonical,
            guards,
        };
        directory.verify()?;
        Ok(directory)
    }

    fn verify(&self) -> std::io::Result<()> {
        windows_direct_directory(&self.selected_path)?;
        if self.guards.is_empty() {
            return windows_direct_directory(&self.path);
        }
        for guard in &self.guards {
            guard.verify()?;
        }
        if same_file::Handle::from_path(&self.selected_path)?
            != same_file::Handle::from_path(&self.path)?
        {
            return Err(changed_export_directory());
        }
        Ok(())
    }

    fn target_is_direct_regular_or_missing(&self, name: &str) -> std::io::Result<bool> {
        use std::os::windows::fs::MetadataExt;

        self.verify()?;
        match fs::symlink_metadata(self.path.join(name)) {
            Ok(metadata) => Ok(metadata.is_file() && metadata.file_attributes() & 0x400 == 0),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn create_new(&self, name: &str) -> std::io::Result<fs::File> {
        self.verify()?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))
    }

    fn rename(&self, temporary: &str, target: &str) -> std::io::Result<()> {
        self.verify()?;
        fs::rename(self.path.join(temporary), self.path.join(target))
    }

    fn remove_file(&self, name: &str) -> std::io::Result<()> {
        self.verify()?;
        fs::remove_file(self.path.join(name))
    }
}

#[cfg(windows)]
struct WindowsDirectoryGuard {
    path: PathBuf,
    handle: fs::File,
}

#[cfg(windows)]
impl WindowsDirectoryGuard {
    fn open(path: &Path) -> std::io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;

        windows_direct_directory(path)?;
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            // Open the directory itself and reject replacement while retained.
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .share_mode(0x0000_0001 | 0x0000_0002);
        let guard = Self {
            path: path.to_path_buf(),
            handle: options.open(path)?,
        };
        guard.verify()?;
        Ok(guard)
    }

    fn verify(&self) -> std::io::Result<()> {
        windows_direct_directory(&self.path)?;
        let retained = self
            .handle
            .try_clone()
            .and_then(same_file::Handle::from_file)?;
        let current = same_file::Handle::from_path(&self.path)?;
        if retained != current {
            return Err(changed_export_directory());
        }
        Ok(())
    }
}

#[cfg(windows)]
fn windows_direct_directory(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
        return Err(changed_export_directory());
    }
    Ok(())
}

fn changed_export_directory() -> std::io::Error {
    std::io::Error::other("target parent changed or is not a direct directory")
}

fn export_sink_error(operation: &'static str, reason: impl Into<String>) -> ExportError {
    ExportError::Sink {
        operation,
        reason: reason.into(),
    }
}

fn export_snapshot(
    snapshot: &UiProjectSnapshot,
) -> Result<ExportProjectSnapshot, ProjectQueryError> {
    let sources = snapshot
        .documents
        .iter()
        .map(|document| {
            (
                document.document_id,
                ExportSource {
                    revision: SourceRevision::from(document.revision.value()),
                    body: document.body.clone(),
                },
            )
        })
        .collect();
    let manuscript = export_nodes(&snapshot.project, NodeId::manuscript_root())?;
    let research = export_nodes(&snapshot.project, NodeId::research_root())?;
    let mut project = ExportProjectSnapshot::new(
        ExportStyleCatalog::new(
            ProjectFormatCodec::default()
                .export_styles(&snapshot.project.styles, &snapshot.styles_css)
                .map_err(|error| ProjectQueryError::new(error.to_string()))?,
        ),
        ExportDefaults {
            emit_titles: snapshot.project.export_settings.emit_titles
                != ProjectExportSetting::Disabled,
            start_new_page: snapshot.project.export_settings.starts_new_page,
        },
        manuscript,
        sources,
    );
    project.research = research;
    Ok(project)
}

fn export_nodes(project: &Project, parent: NodeId) -> Result<Vec<ExportNode>, ProjectQueryError> {
    project
        .nodes
        .children(parent)
        .iter()
        .filter_map(|id| {
            let node = project.nodes.get(*id)?;
            let settings = ExportSettings {
                emit_titles: export_setting(node.export_settings.emit_titles),
                start_new_page: if node.export_settings.starts_new_page {
                    InheritedSetting::Enabled
                } else {
                    InheritedSetting::Inherit
                },
            };
            Some(match node.kind {
                NodeKind::Document(document) => {
                    Ok(ExportNode::document(document, node.title.clone(), settings))
                }
                NodeKind::Group => export_nodes(project, *id)
                    .map(|children| ExportNode::group(node.title.clone(), settings, children)),
                NodeKind::Root(_) => Err(ProjectQueryError::new(
                    "project section contains a nested root",
                )),
            })
        })
        .collect()
}

fn export_setting(setting: ProjectExportSetting) -> InheritedSetting {
    match setting {
        ProjectExportSetting::Inherit => InheritedSetting::Inherit,
        ProjectExportSetting::Enabled => InheritedSetting::Enabled,
        ProjectExportSetting::Disabled => InheritedSetting::Disabled,
    }
}

fn open_export_artifact(
    path: &Path,
    action: ExportArtifactAction,
) -> Result<(), ProjectQueryError> {
    let mut command = if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        if action == ExportArtifactAction::Reveal {
            command.arg("-R");
        }
        command.arg(path);
        command
    } else if cfg!(target_os = "windows") {
        let mut command = Command::new("explorer");
        if action == ExportArtifactAction::Reveal {
            command.arg(format!("/select,{}", path.display()));
        } else {
            command.arg(path);
        }
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(if action == ExportArtifactAction::Reveal {
            path.parent().unwrap_or(path)
        } else {
            path
        });
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| ProjectQueryError::new(format!("open export artifact failed: {error}")))
}

fn export_fault(operation: &'static str, kind: ProductionFaultKind) -> ExportError {
    match kind {
        ProductionFaultKind::Cancelled => ExportError::Cancelled,
        ProductionFaultKind::Io
        | ProductionFaultKind::Corruption
        | ProductionFaultKind::WorkerStopped => ExportError::Sink {
            operation,
            reason: format!("injected {kind:?} fault"),
        },
    }
}

pub(super) fn spellcheck_fault(kind: ProductionFaultKind) -> SpellcheckError {
    match kind {
        ProductionFaultKind::Cancelled => SpellcheckError::QueueFull,
        ProductionFaultKind::Io
        | ProductionFaultKind::Corruption
        | ProductionFaultKind::WorkerStopped => SpellcheckError::WorkerStopped,
    }
}

#[cfg(test)]
mod research_original_copy_tests {
    use super::*;

    #[test]
    fn copies_exact_bytes_and_refuses_targets_inside_the_project() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "parchmint-source-copy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let existing = project.join("project.toml");
        fs::write(&existing, b"existing project").unwrap();
        let target = root.join("source.pdf");
        let original = b"pdf\r\n\0\xff";
        save_original_copy(&project, &target, original).unwrap();
        assert_eq!(fs::read(&target).unwrap(), original);
        assert!(save_original_copy(&project, &existing, original).is_err());
        assert_eq!(fs::read(&existing).unwrap(), b"existing project");
        fs::remove_file(target).unwrap();
        fs::remove_file(existing).unwrap();
        fs::remove_dir(project).unwrap();
        fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod native_export_security_tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[cfg(unix)]
    #[test]
    fn replaced_parent_cannot_redirect_export_publication() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "parchmint-export-parent-swap-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let selected = root.join("selected");
        let retained = root.join("retained");
        let redirected = root.join("redirected");
        fs::create_dir_all(&selected).unwrap();
        fs::create_dir(&redirected).unwrap();
        let target = selected.join("manuscript.html");
        let (mut sink, name, _) = NativeExportSink::acquire(&target).unwrap();
        let capability = parchmint_export_api::ExportTargetCapability::checked(&name).unwrap();
        sink.start(&capability).unwrap();
        sink.write_chunk(b"authored manuscript").unwrap();

        fs::rename(&selected, &retained).unwrap();
        symlink(&redirected, &selected).unwrap();
        assert!(sink.finish().is_err());
        sink.abort();

        assert!(!redirected.join("manuscript.html").exists());
        assert!(!retained.join("manuscript.html").exists());
        assert!(fs::read_dir(&retained).unwrap().next().is_none());
        fs::remove_file(&selected).unwrap();
        fs::remove_dir(&retained).unwrap();
        fs::remove_dir(&redirected).unwrap();
        fs::remove_dir(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn retained_parent_blocks_replacement_and_allows_export() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "parchmint-export-parent-lock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let selected = root.join("selected");
        let moved = root.join("moved");
        fs::create_dir_all(&selected).unwrap();
        let target = selected.join("manuscript.html");
        let (mut sink, name, _) = NativeExportSink::acquire(&target).unwrap();
        let capability = parchmint_export_api::ExportTargetCapability::checked(&name).unwrap();
        sink.start(&capability).unwrap();
        sink.write_chunk(b"authored manuscript").unwrap();

        assert!(fs::rename(&selected, &moved).is_err());
        sink.finish().unwrap();

        drop(sink);
        assert_eq!(fs::read(&target).unwrap(), b"authored manuscript");
        fs::remove_file(&target).unwrap();
        fs::remove_dir(&selected).unwrap();
        fs::remove_dir(&root).unwrap();
    }
}
