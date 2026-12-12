pub(crate) use parchmint_domain::encode_stable_id as stable_id_text;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use parchmint_contracts::{AnnotationThread, generated::RecoveryRecordV1};
use parchmint_domain::{
    CheckpointId, DocumentId, NodeId, NodeKind, Project, ProjectCommand, ProjectRevision,
    ResearchOriginal, ResearchSourceId, Resource, apply_project_command,
};
use parchmint_editor_api::{
    CanonicalComment, CanonicalProjection, EditorPersistenceError, EditorRevision,
};
use parchmint_history_api::{
    CheckpointCategory, CheckpointInput, CheckpointIntentHash, RestorePlan, SnapshotName,
};
use parchmint_project_format::{
    CanonicalAnnotations, CanonicalBytes, CanonicalCodec, CanonicalDocumentUpdate,
    CanonicalDomainUpdate, CanonicalPersistenceFrontier, CanonicalPersistenceFrontierTransition,
    CanonicalProjectEncoding, CanonicalProjectPatch, CanonicalProjectPathMap,
    CanonicalRelativePath, CanonicalResource, CanonicalResourceMetadata, ContentHash, FormatError,
    ProjectFormatCodec,
};
use parchmint_project_repository::{AtomicWritePlan, StagedResource};
use parchmint_recovery_api::{
    RecoveryBaseSnapshot, RecoveryIsolation, RecoveryReplay, VersionedRecoveryPayload,
};
use parchmint_save::{
    ResourceRevision, SaveError, SaveGeneration, SavePriority, SaveRequest, SaveRevisionVector,
    SaveState, SaveTicket,
};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    ApplicationError, DocumentSnapshot, EditorPersistenceCoordinator, EditorPersistenceStatus,
    NativeDocumentStateOwner, NativeProjectCommandDispatcher, RevisionedSaveRequest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceSaveKind {
    Autosave,
    Structural,
    Explicit,
    Final,
    Restoration,
    NamedSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceRevision {
    pub project_revision: ProjectRevision,
    pub documents: BTreeMap<DocumentId, EditorRevision>,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PersistenceSaveHandle(u64);

impl PersistenceSaveHandle {
    pub const fn value(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableProjectionAck {
    pub document: DocumentId,
    pub document_revision: EditorRevision,
    pub recovery_project_revision: ProjectRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceSavedRevision {
    pub requested: PersistenceRevision,
    pub written: PersistenceRevision,
    pub checkpoint: CheckpointId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedDocumentRevision {
    pub document: DocumentId,
    pub revision: PersistenceSavedRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredProjectRevision {
    pub source: CheckpointId,
    pub revision: PersistenceSavedRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDocumentWorkflow {
    pub node: NodeId,
    pub document: DocumentId,
    pub parent: NodeId,
    pub index: usize,
    pub title: String,
}

/// A reviewed Research document with a validated initial body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateResearchDocumentWorkflow {
    pub document: CreateDocumentWorkflow,
    pub body: String,
}

/// A reviewed original and its ordinary Research document. Source bytes are
/// never included in Debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct CreateResearchOriginalWorkflow {
    pub document: CreateDocumentWorkflow,
    pub body: String,
    pub source_id: ResearchSourceId,
    pub original: ResearchOriginal,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for CreateResearchOriginalWorkflow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateResearchOriginalWorkflow")
            .field("document", &self.document)
            .field("source_id", &self.source_id)
            .field("byte_length", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// One authoritative tree move prepared by the UI from a current snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveNodeWorkflow {
    pub node: NodeId,
    pub parent: NodeId,
    pub index: usize,
}

/// A structurally saved set of tree moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveNodesWorkflow {
    pub moves: Vec<MoveNodeWorkflow>,
}

/// One authoritative deletion request over normalized live subtree roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteSubtreesWorkflow {
    pub nodes: Vec<NodeId>,
    pub deleted_at_unix_millis: u64,
}

/// A durable deletion whose tombstones point to the pre-delete checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedSubtreesRevision {
    pub restoring_checkpoint: CheckpointId,
    pub revision: PersistenceSavedRevision,
}

/// An application-owned request to clone one complete live subtree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateSubtreesWorkflow {
    pub sources: Vec<NodeId>,
    pub parent: NodeId,
    pub index: usize,
}

/// Durable duplicate result. Comments, annotations, and source History are
/// intentionally not copied; the duplicate receives only this new structural
/// checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicatedSubtreesRevision {
    pub created_roots: Vec<NodeId>,
    pub node_ids: BTreeMap<NodeId, NodeId>,
    pub document_ids: BTreeMap<DocumentId, DocumentId>,
    pub revision: PersistenceSavedRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceStatus {
    pub state: SaveState,
    pub requested: Option<PersistenceRevision>,
    pub active: Option<PersistenceRevision>,
    pub saved_through: Option<PersistenceRevision>,
    pub recovery_retained_records: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecoveryAcceptance(u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceRecoveryState {
    pub accepted_records: usize,
    pub affected_documents: BTreeMap<DocumentId, EditorRevision>,
    pub isolation: Option<RecoveryIsolation>,
    pub acceptance: Option<RecoveryAcceptance>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectPersistenceError {
    Application(String),
    Projection(String),
    Format(String),
    Save(String),
    History(String),
    OperationInProgress,
    SyncedSnapshotNeedsReopen,
    UnknownSaveHandle,
    UnknownRecoveryAcceptance,
    StateUnavailable,
}

impl fmt::Display for ProjectPersistenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Application(reason) => {
                write!(formatter, "application persistence failed: {reason}")
            }
            Self::Projection(reason) => write!(formatter, "editor persistence failed: {reason}"),
            Self::Format(reason) => write!(formatter, "canonical encoding failed: {reason}"),
            Self::Save(reason) => write!(formatter, "project save failed: {reason}"),
            Self::History(reason) => write!(formatter, "History restore failed: {reason}"),
            Self::OperationInProgress => {
                formatter.write_str("another project persistence operation is still pending")
            }
            Self::SyncedSnapshotNeedsReopen => {
                formatter.write_str("reopen the project to finish applying the synced checkpoint")
            }
            Self::UnknownSaveHandle => formatter.write_str("save handle is not pending"),
            Self::UnknownRecoveryAcceptance => {
                formatter.write_str("recovery acceptance is not pending")
            }
            Self::StateUnavailable => {
                formatter.write_str("project persistence state is unavailable")
            }
        }
    }
}

impl Error for ProjectPersistenceError {}

impl From<ApplicationError> for ProjectPersistenceError {
    fn from(error: ApplicationError) -> Self {
        Self::Application(error.to_string())
    }
}

impl From<parchmint_domain::DomainError> for ProjectPersistenceError {
    fn from(error: parchmint_domain::DomainError) -> Self {
        Self::Application(error.to_string())
    }
}

impl From<EditorPersistenceError> for ProjectPersistenceError {
    fn from(error: EditorPersistenceError) -> Self {
        Self::Projection(error.to_string())
    }
}

impl From<FormatError> for ProjectPersistenceError {
    fn from(error: FormatError) -> Self {
        Self::Format(error.to_string())
    }
}

impl From<SaveError> for ProjectPersistenceError {
    fn from(error: SaveError) -> Self {
        Self::Save(error.to_string())
    }
}

struct CanonicalState {
    resources: BTreeMap<CanonicalRelativePath, Vec<u8>>,
    complete_resources: BTreeMap<CanonicalRelativePath, CanonicalResourceMetadata>,
    paths: CanonicalProjectPathMap,
    frontier: CanonicalPersistenceFrontier,
    /// Bytes removed by a successful undo remain available to redo in this
    /// session, just as the associated project undo entry does.
    retired_originals: BTreeMap<ResearchSourceId, Vec<u8>>,
}

struct PendingSave {
    ticket: SaveTicket,
    capture: RevisionedSaveRequest,
    patch: CanonicalProjectPatch,
}

#[derive(Clone)]
struct PendingRecovery {
    replay: RecoveryReplay,
}

pub struct ProjectPersistenceCoordinator {
    commands: Arc<NativeProjectCommandDispatcher>,
    documents: Arc<NativeDocumentStateOwner>,
    editor: Arc<EditorPersistenceCoordinator>,
    recovery_base: Mutex<RecoveryBaseSnapshot>,
    canonical: Mutex<CanonicalState>,
    pending_saves: Mutex<BTreeMap<PersistenceSaveHandle, PendingSave>>,
    pending_recovery: Mutex<BTreeMap<RecoveryAcceptance, PendingRecovery>>,
    next_handle: Mutex<u64>,
    workflow: Mutex<()>,
    synced_snapshot_needs_reopen: AtomicBool,
}

fn continuity_evidence_changed() -> ProjectPersistenceError {
    ProjectPersistenceError::Application(
        "Continuity evidence changed or is ambiguous. Run the check again.".into(),
    )
}

impl ProjectPersistenceCoordinator {
    /// Publishes a reviewed decision through the project command lane and
    /// returns only after its manifest and compatibility marker are durable.
    /// Repeating the same record after a failed save safely retries that save.
    pub fn set_continuity_decision(
        &self,
        record: parchmint_domain::ContinuityDecisionRecord,
        expected: Option<parchmint_domain::ContinuityDecisionRecord>,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        self.set_continuity_decision_with_hook(record, expected, || {})
    }

    #[cfg(test)]
    pub(crate) fn set_continuity_decision_after_validation(
        &self,
        record: parchmint_domain::ContinuityDecisionRecord,
        expected: Option<parchmint_domain::ContinuityDecisionRecord>,
        after_validation: impl FnOnce(),
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        self.set_continuity_decision_with_hook(record, expected, after_validation)
    }

    fn set_continuity_decision_with_hook(
        &self,
        record: parchmint_domain::ContinuityDecisionRecord,
        expected: Option<parchmint_domain::ContinuityDecisionRecord>,
        after_validation: impl FnOnce(),
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        record.validate()?;
        let (project, generation) = self.commands.continuity_validation_start()?;
        let retry = project.continuity_decisions.get(&record.id) == Some(&record);
        if !retry {
            self.validate_continuity_evidence(&project, &record)?;
        }
        after_validation();
        let _workflow = self.lock_workflow()?;
        self.commands
            .set_continuity_decision_if_current(
                ProjectCommand::SetContinuityDecision {
                    record: Box::new(record),
                    expected: expected.map(Box::new),
                },
                generation,
            )?
            .ok_or_else(continuity_evidence_changed)?;
        let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        self.await_save(handle)
    }

    fn validate_continuity_evidence(
        &self,
        project: &Project,
        record: &parchmint_domain::ContinuityDecisionRecord,
    ) -> Result<(), ProjectPersistenceError> {
        use parchmint_editor_api::CanonicalDocumentLoad;
        use parchmint_editor_core::EditorCoreSession;
        let invalid = continuity_evidence_changed;
        for evidence in &record.evidence {
            let text = if let Some(original) = &evidence.original {
                let source = project
                    .research_originals
                    .get(&original.source_id)
                    .ok_or_else(invalid)?;
                if source.document != evidence.document
                    || source.sha256 != original.sha256
                    || source.byte_length > crate::research_text::MAX_TEXT_BYTES as u64
                {
                    return Err(invalid());
                }
                let bytes = self.research_original_bytes(original.source_id)?;
                crate::research_text::extract(&source.media_type, &bytes).map_err(|_| invalid())?
            } else {
                let snapshot = self
                    .documents
                    .snapshot(evidence.document)
                    .map_err(|_| invalid())?;
                if snapshot.revision.value() != evidence.revision {
                    return Err(invalid());
                }
                let mut load = CanonicalDocumentLoad::new(evidence.document, &snapshot.body);
                load.revision = snapshot.revision;
                let session = EditorCoreSession::open(load).map_err(|_| invalid())?;
                let text = session.canonical_projection().semantic().plain_text();
                if !evidence.matches_source(&text) {
                    return Err(invalid());
                }
                text
            };
            if !evidence.occurs_uniquely(&text) {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn new(
        commands: Arc<NativeProjectCommandDispatcher>,
        documents: Arc<NativeDocumentStateOwner>,
        editor: Arc<EditorPersistenceCoordinator>,
        recovery_base: RecoveryBaseSnapshot,
        resources: BTreeMap<CanonicalRelativePath, Vec<u8>>,
        paths: CanonicalProjectPathMap,
    ) -> Self {
        let frontier = canonical_frontier(&resources).unwrap_or_default();
        let complete_resources = canonical_resource_metadata(&resources, &paths, &frontier);
        Self {
            commands,
            documents,
            editor,
            recovery_base: Mutex::new(recovery_base),
            canonical: Mutex::new(CanonicalState {
                resources,
                complete_resources,
                paths,
                frontier,
                retired_originals: BTreeMap::new(),
            }),
            pending_saves: Mutex::new(BTreeMap::new()),
            pending_recovery: Mutex::new(BTreeMap::new()),
            next_handle: Mutex::new(1),
            workflow: Mutex::new(()),
            synced_snapshot_needs_reopen: AtomicBool::new(false),
        }
    }

    pub fn register_loaded_document_base(
        &self,
        document: DocumentId,
        revision: EditorRevision,
        hash: parchmint_recovery_api::ContentHash,
    ) -> Result<(), ProjectPersistenceError> {
        let revision = parchmint_recovery_api::DocumentRevision::from(revision.value());
        if !self
            .editor
            .register_document_base(document, revision, hash)?
        {
            return Ok(());
        }
        let mut base = self
            .recovery_base
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
        base.revisions.documents.insert(document, revision);
        base.hashes.insert(
            parchmint_recovery_api::ResourceId::DocumentById {
                document_id: stable_id_text(document.as_bytes()),
            },
            hash,
        );
        Ok(())
    }

    fn register_current_document_base(
        &self,
        document: DocumentId,
    ) -> Result<(), ProjectPersistenceError> {
        let snapshot = self.documents.snapshot(document)?;
        let annotations = CanonicalAnnotations::from_typed(
            stable_id_text(document.as_bytes()),
            &snapshot
                .comments
                .iter()
                .map(AnnotationThread::from)
                .collect::<Vec<_>>(),
        )?;
        let annotation_bytes = ProjectFormatCodec::default()
            .encode(&CanonicalResource::Annotations(annotations))?
            .bytes;
        self.register_loaded_document_base(
            document,
            snapshot.revision,
            recovery_document_content_hash(snapshot.body.as_bytes(), Some(&annotation_bytes)),
        )
    }

    pub fn persist_editor_projection(
        &self,
        projection: CanonicalProjection,
    ) -> Result<DurableProjectionAck, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        self.commands.accept_editor_projection(&projection)?;
        let capture = self.commands.recovery_revision_request()?;
        let mut revisions = save_revisions(&capture, None);
        revisions.open_documents.insert(
            projection.document_id(),
            parchmint_recovery_api::DocumentRevision::from(projection.revision().value()),
        );
        revisions
            .closed_resources
            .remove(&parchmint_project_format::ResourceId::DocumentById {
                document_id: stable_id_text(projection.document_id().as_bytes()),
            });
        let record_id = format!(
            "{}-{}-{}",
            stable_id_text(projection.document_id().as_bytes()),
            projection.revision().value(),
            capture.generation
        );
        let annotation_document_id = stable_id_text(projection.document_id().as_bytes());
        let annotations = CanonicalAnnotations::from_typed(
            annotation_document_id.clone(),
            &projection
                .comments()
                .iter()
                .map(AnnotationThread::from)
                .collect::<Vec<_>>(),
        )?;
        let annotation_value =
            serde_json::to_value(parchmint_contracts::generated::AnnotationSidecarV1 {
                schema: "parchmint.annotation-sidecar/v1".into(),
                document_id: annotation_document_id,
                threads: annotations.threads().to_vec(),
            })
            .map_err(|error| ProjectPersistenceError::Format(error.to_string()))?;
        let annotation_bytes = ProjectFormatCodec::default()
            .encode(&CanonicalResource::Annotations(annotations))?
            .bytes;
        let payload = VersionedRecoveryPayload::V1(RecoveryRecordV1 {
            schema: "parchmint.recovery-record/v1".into(),
            record_id,
            operations: vec![json!({
                "kind": "replace-document",
                "document_id": stable_id_text(projection.document_id().as_bytes()),
                "revision": projection.revision().value(),
                "body": projection.body(),
                "annotations": annotation_value,
            })],
        });
        let result_hash = recovery_document_content_hash(
            projection.body().as_bytes(),
            Some(annotation_bytes.as_slice()),
        );
        let durable = self.editor.persist_projection_with_document_hash(
            &projection,
            &revisions,
            payload,
            result_hash,
        )?;
        let frontier = self.editor.acknowledge_recovery(durable)?;
        Ok(DurableProjectionAck {
            document: projection.document_id(),
            document_revision: projection.revision(),
            recovery_project_revision: frontier.project_revision,
        })
    }

    pub fn request_save(
        &self,
        kind: PersistenceSaveKind,
    ) -> Result<(PersistenceSaveHandle, PersistenceRevision), ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        self.request_save_inner(kind, None)
    }

    /// Establishes a canonical manifest for a project's first sync checkpoint,
    /// including older projects whose manifest predates the stored outline.
    pub fn request_initial_sync_checkpoint(
        &self,
    ) -> Result<(PersistenceSaveHandle, PersistenceRevision), ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let (capture, snapshot) = self.commands.capture_save_state()?;
        self.request_save_captured(
            PersistenceSaveKind::Structural,
            None,
            capture,
            snapshot,
            true,
        )
    }

    /// Starts an ordinary save only when the captured authored frontier is
    /// dirty. Named snapshots, restoration, and structural workflows use the
    /// unconditional path because their checkpoint is itself meaningful.
    pub fn request_save_if_changed(
        &self,
        kind: PersistenceSaveKind,
    ) -> Result<Option<(PersistenceSaveHandle, PersistenceRevision)>, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if !matches!(
            kind,
            PersistenceSaveKind::Autosave
                | PersistenceSaveKind::Explicit
                | PersistenceSaveKind::Final
        ) {
            return self.request_save_inner(kind, None).map(Some);
        }
        let Some((capture, snapshot)) = self.commands.capture_save_state_if_dirty()? else {
            return Ok(None);
        };
        self.request_save_captured(kind, None, capture, snapshot, false)
            .map(Some)
    }

    pub fn has_unsaved_changes(&self) -> Result<bool, ProjectPersistenceError> {
        self.commands.has_unsaved_changes().map_err(Into::into)
    }

    fn request_save_inner(
        &self,
        kind: PersistenceSaveKind,
        name: Option<SnapshotName>,
    ) -> Result<(PersistenceSaveHandle, PersistenceRevision), ProjectPersistenceError> {
        let (capture, snapshot) = self.commands.capture_save_state()?;
        self.request_save_captured(kind, name, capture, snapshot, false)
    }

    fn request_save_captured(
        &self,
        kind: PersistenceSaveKind,
        name: Option<SnapshotName>,
        capture: RevisionedSaveRequest,
        snapshot: crate::AuthoredProjectSnapshot,
        write_manifest: bool,
    ) -> Result<(PersistenceSaveHandle, PersistenceRevision), ProjectPersistenceError> {
        let project = snapshot.project;
        let loaded_documents = snapshot
            .documents
            .into_iter()
            .map(|snapshot| (snapshot.document_id, snapshot))
            .collect::<BTreeMap<_, _>>();
        let dirty_documents = capture
            .dirty_resources
            .iter()
            .filter_map(|resource| match resource {
                Resource::Document(document) => Some(*document),
                Resource::Manifest | Resource::Styles | Resource::Dictionary => None,
            })
            .map(|document| {
                loaded_documents
                    .get(&document)
                    .cloned()
                    .map(|snapshot| (document, snapshot))
                    .ok_or(crate::ApplicationError::MissingDocument { document })
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let mut update = CanonicalDomainUpdate {
            manifest: write_manifest || capture.dirty_resources.contains(Resource::Manifest),
            styles: capture.dirty_resources.contains(Resource::Styles),
            dictionary: capture.dirty_resources.contains(Resource::Dictionary),
            research_originals: BTreeMap::new(),
            documents: dirty_documents
                .iter()
                .map(|(document, snapshot)| {
                    (
                        *document,
                        CanonicalDocumentUpdate {
                            body: snapshot.body.clone(),
                            annotations: snapshot
                                .comments
                                .iter()
                                .map(AnnotationThread::from)
                                .collect(),
                        },
                    )
                })
                .collect(),
        };
        let document_revisions = capture
            .open_documents
            .iter()
            .chain(capture.closed_documents.iter())
            .map(|(document, revision)| (*document, revision.value()))
            .collect();
        let canonical = self
            .canonical
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
        for id in project
            .research_originals
            .keys()
            .filter(|id| !canonical.paths.research_originals.contains_key(id))
        {
            let bytes = canonical.retired_originals.get(id).ok_or_else(|| {
                ProjectPersistenceError::Application(
                    "Research original bytes are unavailable for this save".into(),
                )
            })?;
            update.research_originals.insert(*id, bytes.clone());
        }
        let persistence_frontier = CanonicalPersistenceFrontier {
            recovery_project_revision: self
                .editor
                .frontier()
                .ok_or(ProjectPersistenceError::StateUnavailable)?
                .project_revision
                .value(),
            document_revisions,
            ..Default::default()
        };
        let codec = ProjectFormatCodec::default();
        let patch = codec.encode_domain_project_patch(
            &project,
            &update,
            &canonical.resources,
            &canonical.complete_resources,
            &canonical.paths,
            CanonicalPersistenceFrontierTransition {
                previous: &canonical.frontier,
                next: &persistence_frontier,
            },
        );
        let mut patch = match patch {
            Ok(patch) => patch,
            Err(FormatError::InvalidDocument(_)) => {
                let documents = project
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| match node.kind {
                        NodeKind::Document(document) => Some(document),
                        NodeKind::Root(_) | NodeKind::Group => None,
                    })
                    .map(|document| {
                        self.documents
                            .snapshot(document)
                            .map(|snapshot| (document, snapshot))
                    })
                    .collect::<Result<BTreeMap<_, _>, _>>()?;
                let mut fallback_resources = canonical.resources.clone();
                for (id, bytes) in &update.research_originals {
                    let path = CanonicalRelativePath::parse(format!(
                        "research/originals/{}.bin",
                        stable_id_text(id.as_bytes())
                    ))?;
                    fallback_resources.insert(path, bytes.clone());
                }
                let encoding = codec.encode_domain_project_with_annotations(
                    &project,
                    &documents
                        .iter()
                        .map(|(document, snapshot)| (*document, snapshot.body.clone()))
                        .collect(),
                    &documents
                        .iter()
                        .map(|(document, snapshot)| {
                            (
                                *document,
                                snapshot
                                    .comments
                                    .iter()
                                    .map(AnnotationThread::from)
                                    .collect(),
                            )
                        })
                        .collect(),
                    &fallback_resources,
                    &canonical.paths,
                    &persistence_frontier,
                )?;
                patch_from_encoding(encoding)
            }
            Err(error) => return Err(error.into()),
        };
        // A named or structural checkpoint can intentionally capture an
        // already-clean project. The filesystem writer requires at least one
        // atomic operation, so rewrite the unchanged manifest to establish
        // the otherwise no-op checkpoint as a durable boundary.
        if matches!(
            kind,
            PersistenceSaveKind::Structural | PersistenceSaveKind::NamedSnapshot
        ) && patch.resources.is_empty()
            && patch.deletions.is_empty()
        {
            let manifest_path = CanonicalRelativePath::parse("project.toml")?;
            let metadata = patch
                .complete_resources
                .get(&manifest_path)
                .ok_or_else(|| {
                    ProjectPersistenceError::Application(
                        "canonical manifest is unavailable for a checkpoint".to_owned(),
                    )
                })?;
            let bytes = canonical
                .resources
                .get(&manifest_path)
                .cloned()
                .ok_or_else(|| {
                    ProjectPersistenceError::Application(
                        "canonical manifest bytes are unavailable for a checkpoint".to_owned(),
                    )
                })?;
            patch.resources.insert(
                manifest_path.clone(),
                CanonicalBytes {
                    resource: metadata.resource.clone(),
                    path: manifest_path,
                    bytes,
                    hash: metadata.hash,
                },
            );
        }
        drop(canonical);
        let revisions = save_revisions_from_patch(&capture, &patch);
        let projection = dirty_documents
            .values()
            .find(|snapshot| capture.open_documents.contains_key(&snapshot.document_id))
            .cloned()
            .or_else(|| {
                loaded_documents
                    .values()
                    .find(|snapshot| capture.open_documents.contains_key(&snapshot.document_id))
                    .cloned()
            })
            // A project can become document-empty after deletion. The editor
            // save bridge still needs a projection token, so use a retained
            // open record without reintroducing it into authored snapshots.
            .or_else(|| {
                self.documents
                    .snapshots()
                    .ok()?
                    .into_iter()
                    .find(|snapshot| capture.open_documents.contains_key(&snapshot.document_id))
            });
        let request =
            materialize_patch_save_request(kind, name, &capture, revisions.clone(), &patch);
        let ticket = match projection {
            Some(document) => {
                let projection = CanonicalProjection::new(
                    document.document_id,
                    document.revision,
                    document.body,
                    Vec::new(),
                    Vec::new(),
                    0,
                );
                self.editor.submit_save(&projection, request)?
            }
            None if kind == PersistenceSaveKind::Structural
                && capture.open_documents.is_empty() =>
            {
                self.editor.submit_project_only_save(request)?
            }
            None => {
                return Err(ProjectPersistenceError::Application(
                    "project has no document available for a revisioned save".into(),
                ));
            }
        };
        let handle = {
            let mut next = self
                .next_handle
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
            let handle = PersistenceSaveHandle(*next);
            *next = next.saturating_add(1);
            handle
        };
        self.pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .insert(
                handle,
                PendingSave {
                    ticket,
                    capture,
                    patch,
                },
            );
        Ok((handle, persistence_revision(&revisions)))
    }

    pub fn await_save(
        &self,
        handle: PersistenceSaveHandle,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        let pending = self
            .pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .remove(&handle)
            .ok_or(ProjectPersistenceError::UnknownSaveHandle)?;
        let acknowledgement = match pending.ticket.wait() {
            Ok(acknowledgement) => acknowledgement,
            Err(error) => {
                self.editor
                    .mark_error(EditorPersistenceError::Save(error.clone()));
                return Err(error.into());
            }
        };
        let recovery_base = recovery_base_from_patch(
            &self
                .recovery_base
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?
                .clone(),
            &pending.patch,
        );
        self.editor.retire_recovery_through(&recovery_base)?;
        self.editor.acknowledge_save(&acknowledgement)?;
        self.commands.acknowledge_save(&pending.capture)?;
        self.commands.with_retained_research_originals(
            |retained_originals| -> Result<(), ProjectPersistenceError> {
                let mut canonical = self
                    .canonical
                    .lock()
                    .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
                for path in &pending.patch.deletions {
                    if let Some(bytes) = canonical.resources.remove(path)
                        && let Some(id) = path
                            .research_original_id()
                            .and_then(parchmint_domain::decode_stable_id)
                    {
                        canonical
                            .retired_originals
                            .insert(ResearchSourceId::from_bytes(id), bytes);
                    }
                }
                for (path, resource) in &pending.patch.resources {
                    canonical
                        .resources
                        .insert(path.clone(), resource.bytes.clone());
                    if let Some(id) = path
                        .research_original_id()
                        .and_then(parchmint_domain::decode_stable_id)
                    {
                        canonical
                            .retired_originals
                            .remove(&ResearchSourceId::from_bytes(id));
                    }
                }
                canonical.complete_resources = pending.patch.complete_resources;
                canonical.paths = pending.patch.paths;
                canonical.frontier = pending.patch.persistence_frontier;
                canonical
                    .retired_originals
                    .retain(|id, _| retained_originals.contains(id));
                Ok(())
            },
        )??;
        *self
            .recovery_base
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)? = recovery_base;
        Ok(PersistenceSavedRevision {
            requested: persistence_revision(&acknowledgement.requested_revisions),
            written: persistence_revision(&acknowledgement.written_revisions),
            checkpoint: acknowledgement.checkpoint,
        })
    }

    /// Creates the tree node and default canonical document state as one
    /// in-memory mutation, then commits the resulting structural snapshot.
    /// A save failure leaves the complete new document dirty and recoverable;
    /// it never leaves a node without its document body.
    pub fn create_document(
        &self,
        request: CreateDocumentWorkflow,
    ) -> Result<CreatedDocumentRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let command = crate::ProjectCommand::create_document(
            request.node,
            request.document,
            request.parent,
            request.index,
            request.title,
        );
        self.commands.execute_now(command)?;
        let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        let revision = self.await_save(handle)?;
        self.register_current_document_base(request.document)?;
        Ok(CreatedDocumentRevision {
            document: request.document,
            revision,
        })
    }

    pub fn create_research_document(
        &self,
        request: CreateResearchDocumentWorkflow,
    ) -> Result<CreatedDocumentRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let current = self.commands.project()?;
        if current.nodes.section(request.document.parent)
            != Some(parchmint_domain::ProjectSection::Research)
        {
            return Err(ProjectPersistenceError::Application(
                "Research imports require a destination in Research".into(),
            ));
        }
        if request.body.len() > 512 * 1024 {
            return Err(ProjectPersistenceError::Application(
                "Research import is too large".into(),
            ));
        }
        let body = ProjectFormatCodec::default()
            .decode_document(request.body.as_bytes())?
            .as_html()
            .to_owned();
        let document = request.document;
        if let Some(node) = current.nodes.get(document.node) {
            if node.kind != NodeKind::Document(document.document)
                || node.title != document.title
                || current.nodes.parent(document.node) != Some(document.parent)
                || self.documents.snapshot(document.document)?.body != body
                || current
                    .research_originals
                    .values()
                    .any(|source| source.document == document.document)
            {
                return Err(ProjectPersistenceError::Application(
                    "Research import identity is already in use".into(),
                ));
            }
            let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
            let revision = self.await_save(handle)?;
            self.register_current_document_base(document.document)?;
            return Ok(CreatedDocumentRevision {
                document: document.document,
                revision,
            });
        }
        self.commands.create_document_with_body(
            ProjectCommand::create_document(
                document.node,
                document.document,
                document.parent,
                document.index,
                document.title,
            ),
            body,
        )?;
        let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        let revision = self.await_save(handle)?;
        self.register_current_document_base(document.document)?;
        Ok(CreatedDocumentRevision {
            document: document.document,
            revision,
        })
    }

    /// Stages the exact original and creates its Research document as one
    /// undoable project action, then saves the manifest, body, and bytes in the
    /// normal multi-file transaction. A failed save retains the dirty action
    /// and original in memory for the ordinary retry path.
    pub fn create_research_original(
        &self,
        request: CreateResearchOriginalWorkflow,
    ) -> Result<CreatedDocumentRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if request.bytes.len() as u64 > parchmint_domain::MAX_RESEARCH_ORIGINAL_BYTES
            || request.original.byte_length != request.bytes.len() as u64
            || request.original.sha256 != *ContentHash::of_bytes(&request.bytes).as_bytes()
            || request.original.document != request.document.document
        {
            return Err(ProjectPersistenceError::Application(
                "Research original is too large or does not match its metadata".into(),
            ));
        }
        if request.body.len() > 512 * 1024 {
            return Err(ProjectPersistenceError::Application(
                "Research import is too large".into(),
            ));
        }
        let body = ProjectFormatCodec::default()
            .decode_document(request.body.as_bytes())?
            .as_html()
            .to_owned();
        {
            let mut canonical = self
                .canonical
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
            if canonical
                .paths
                .research_originals
                .contains_key(&request.source_id)
                || canonical.retired_originals.contains_key(&request.source_id)
            {
                return Err(ProjectPersistenceError::Application(
                    "Research source identity is already in use".into(),
                ));
            }
            canonical
                .retired_originals
                .insert(request.source_id, request.bytes);
        }
        let document = request.document;
        let result = self.commands.create_document_with_body(
            ProjectCommand::CreateResearchOriginal {
                id: document.node,
                document_id: document.document,
                parent: document.parent,
                index: document.index,
                title: document.title,
                source_id: request.source_id,
                original: Box::new(request.original),
            },
            body,
        );
        if let Err(error) = result {
            self.canonical
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?
                .retired_originals
                .remove(&request.source_id);
            return Err(error.into());
        }
        let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        let revision = self.await_save(handle)?;
        self.register_current_document_base(document.document)?;
        Ok(CreatedDocumentRevision {
            document: document.document,
            revision,
        })
    }

    /// Completes a previously accepted import after a save failure without
    /// downloading the source or creating a second document.
    pub fn retry_research_original(
        &self,
        source_id: ResearchSourceId,
        document: &CreateDocumentWorkflow,
        body: &str,
    ) -> Result<CreatedDocumentRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let project = self.commands.project()?;
        let node = project.nodes.get(document.node).ok_or_else(|| {
            ProjectPersistenceError::Application("Research import is no longer available".into())
        })?;
        let original = project.research_originals.get(&source_id).ok_or_else(|| {
            ProjectPersistenceError::Application("Research import is no longer available".into())
        })?;
        if node.kind != NodeKind::Document(document.document)
            || original.document != document.document
            || node.title != document.title
            || project.nodes.parent(document.node) != Some(document.parent)
            || self.documents.snapshot(document.document)?.body
                != ProjectFormatCodec::default()
                    .decode_document(body.as_bytes())?
                    .as_html()
        {
            return Err(ProjectPersistenceError::Application(
                "Research import identity is already in use".into(),
            ));
        }
        let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        let revision = self.await_save(handle)?;
        self.register_current_document_base(document.document)?;
        Ok(CreatedDocumentRevision {
            document: document.document,
            revision,
        })
    }

    /// Flushes the exact pre-delete state, associates every new tombstone with
    /// that immutable checkpoint, then durably saves the post-delete project.
    pub fn delete_subtrees(
        &self,
        request: DeleteSubtreesWorkflow,
    ) -> Result<DeletedSubtreesRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let current = self.commands.project()?;
        let nodes = normalized_subtree_roots(&current, &request.nodes)?;
        if nodes.is_empty() || nodes.iter().any(|node| node.is_fixed_root()) {
            return Err(ProjectPersistenceError::Application(
                "delete workflow requires at least one non-root subtree".into(),
            ));
        }

        // Validate the full command sequence before publishing any mutation.
        let mut simulated = current;
        for node in &nodes {
            simulated = apply_project_command(
                &simulated,
                simulated.revision,
                ProjectCommand::delete_node(*node),
            )?
            .project;
        }

        let (before_handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        let restoring_checkpoint = self.await_save(before_handle)?.checkpoint;
        for node in nodes {
            self.commands
                .execute_now(ProjectCommand::delete_node_from_checkpoint(
                    node,
                    request.deleted_at_unix_millis,
                    restoring_checkpoint,
                ))?;
        }
        let (after_handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        let revision = self.await_save(after_handle)?;
        Ok(DeletedSubtreesRevision {
            restoring_checkpoint,
            revision,
        })
    }

    /// Restores one tombstoned subtree without rewinding unrelated project
    /// work. Its document bodies are rehydrated from the exact immutable
    /// pre-delete checkpoint before the tree becomes live again.
    pub fn restore_deleted_subtree(
        &self,
        node: NodeId,
        plan: RestorePlan,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let current = self.commands.project()?;
        let tombstone = current.deleted.get(&node).ok_or_else(|| {
            ProjectPersistenceError::Application("deleted item is no longer available".into())
        })?;
        let checkpoint = tombstone.restoring_checkpoint.ok_or_else(|| {
            ProjectPersistenceError::History(
                "deleted item has no recoverable pre-delete checkpoint".into(),
            )
        })?;
        if plan.source() != checkpoint {
            return Err(ProjectPersistenceError::History(
                "History returned a checkpoint that does not match the deleted item".into(),
            ));
        }

        let historical_resources = validated_restore_resources(&plan)?;
        let (_, _, historical_frontier, historical_bodies, historical_comments) =
            decode_restored_project(current.id, &historical_resources)?;
        let restored = tombstone
            .subtree
            .iter()
            .filter_map(|snapshot| match snapshot.node.kind {
                NodeKind::Document(document) => Some(document),
                NodeKind::Root(_) | NodeKind::Group => None,
            })
            .map(|document| {
                let body = historical_bodies.get(&document).ok_or_else(|| {
                    ProjectPersistenceError::History(format!(
                        "pre-delete checkpoint does not contain restored document {document:?}"
                    ))
                })?;
                let historical_revision = historical_frontier
                    .document_revisions
                    .get(&document)
                    .copied()
                    .unwrap_or_default();
                let current_revision = self
                    .documents
                    .snapshot(document)
                    .map(|snapshot| snapshot.revision.value())
                    .unwrap_or_default();
                Ok(crate::DocumentSnapshot {
                    document_id: document,
                    body: body.clone(),
                    comments: historical_comments
                        .get(&document)
                        .cloned()
                        .unwrap_or_default(),
                    revision: EditorRevision::from(
                        historical_revision.max(current_revision).saturating_add(1),
                    ),
                    visibility: crate::DocumentVisibility::Closed,
                })
            })
            .collect::<Result<Vec<_>, ProjectPersistenceError>>()?;
        self.commands
            .restore_deleted_with_documents(node, restored)?;
        let (handle, _) = self.request_save_inner(PersistenceSaveKind::Structural, None)?;
        self.await_save(handle)
    }

    /// Applies preflighted domain `MoveNode` commands and durably commits the
    /// resulting hierarchy before returning to the session.
    pub fn move_nodes(
        &self,
        request: MoveNodesWorkflow,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if request.moves.is_empty() {
            return Err(ProjectPersistenceError::Application(
                "move workflow requires at least one node".to_owned(),
            ));
        }

        if !self
            .pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .is_empty()
        {
            return Err(ProjectPersistenceError::OperationInProgress);
        }
        let current = self.commands.complete_authored_snapshot()?;
        let mut simulated = current.project;
        for movement in &request.moves {
            let command = ProjectCommand::move_node(movement.node, movement.parent, movement.index);
            simulated = apply_project_command(&simulated, simulated.revision, command)?.project;
        }
        self.persist_prepared_state(simulated, current.documents, None)
    }

    /// Clones one group or document subtree with fresh identities. The entire
    /// canonical image is written before the prepared project and documents
    /// become visible, so save failure cannot publish a partial duplicate.
    pub fn duplicate_subtrees(
        &self,
        request: DuplicateSubtreesWorkflow,
    ) -> Result<DuplicatedSubtreesRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if !self
            .pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .is_empty()
        {
            return Err(ProjectPersistenceError::OperationInProgress);
        }

        let current = self.commands.complete_authored_snapshot()?;
        let prepared = prepare_duplicates(&current.project, &current.documents, &request)?;
        let originals = {
            let canonical = self
                .canonical
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
            let mut originals = BTreeMap::new();
            for (old, new) in &prepared.source_ids {
                let old_path = canonical.paths.research_originals.get(old).ok_or_else(|| {
                    ProjectPersistenceError::Application(
                        "Original source is unavailable for copying".into(),
                    )
                })?;
                let bytes = canonical.resources.get(old_path).ok_or_else(|| {
                    ProjectPersistenceError::Application(
                        "Original source is unavailable for copying".into(),
                    )
                })?;
                let new_path = CanonicalRelativePath::parse(format!(
                    "research/originals/{}.bin",
                    stable_id_text(new.as_bytes())
                ))?;
                originals.insert(new_path, bytes.clone());
            }
            originals
        };
        let revision = self.persist_prepared_state_with_originals(
            prepared.project.clone(),
            prepared.documents.clone(),
            None,
            originals,
        )?;

        Ok(DuplicatedSubtreesRevision {
            created_roots: prepared.created_roots,
            node_ids: prepared.node_ids,
            document_ids: prepared.document_ids,
            revision,
        })
    }

    fn persist_prepared_state(
        &self,
        project: Project,
        documents: Vec<DocumentSnapshot>,
        restored_document: Option<DocumentId>,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        self.persist_prepared_state_with_originals(
            project,
            documents,
            restored_document,
            BTreeMap::new(),
        )
    }

    fn persist_prepared_state_with_originals(
        &self,
        project: Project,
        documents: Vec<DocumentSnapshot>,
        restored_document: Option<DocumentId>,
        additional_originals: BTreeMap<CanonicalRelativePath, Vec<u8>>,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        let recovery_project_revision = self
            .editor
            .frontier()
            .ok_or(ProjectPersistenceError::StateUnavailable)?
            .project_revision
            .next();
        let frontier = CanonicalPersistenceFrontier {
            recovery_project_revision: recovery_project_revision.value(),
            document_revisions: documents
                .iter()
                .map(|document| (document.document_id, document.revision.value()))
                .collect(),
            ..Default::default()
        };
        let canonical = self
            .canonical
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
        let mut existing_resources = canonical.resources.clone();
        for (path, bytes) in additional_originals {
            if existing_resources.insert(path, bytes).is_some() {
                return Err(ProjectPersistenceError::Application(
                    "Original source identity is already in use".into(),
                ));
            }
        }
        let encoding = ProjectFormatCodec::default().encode_domain_project_with_annotations(
            &project,
            &documents
                .iter()
                .map(|document| (document.document_id, document.body.clone()))
                .collect(),
            &documents
                .iter()
                .filter(|_| restored_document.is_some())
                .map(|document| {
                    (
                        document.document_id,
                        document
                            .comments
                            .iter()
                            .map(AnnotationThread::from)
                            .collect(),
                    )
                })
                .collect(),
            &existing_resources,
            &canonical.paths,
            &frontier,
        )?;
        drop(canonical);

        let capture = self.commands.capture_save_request()?;
        let mut revisions = save_revisions(&capture, Some(&encoding));
        revisions.project_revision = project.revision;
        revisions.open_documents.clear();
        revisions.closed_resources.retain(|resource, _| {
            !matches!(
                resource,
                parchmint_project_format::ResourceId::DocumentById { .. }
            )
        });
        for document in &documents {
            match document.visibility {
                crate::DocumentVisibility::Open | crate::DocumentVisibility::Hidden => {
                    revisions.open_documents.insert(
                        document.document_id,
                        parchmint_recovery_api::DocumentRevision::from(document.revision.value()),
                    );
                }
                crate::DocumentVisibility::Closed => {
                    revisions.closed_resources.insert(
                        parchmint_project_format::ResourceId::DocumentById {
                            document_id: stable_id_text(document.document_id.as_bytes()),
                        },
                        ResourceRevision::from(document.revision.value()),
                    );
                }
            }
        }
        let mut request = materialize_save_request(
            if restored_document.is_some() {
                PersistenceSaveKind::Restoration
            } else {
                PersistenceSaveKind::Structural
            },
            None,
            &capture,
            revisions,
            &encoding,
        );
        if let Some(document) = restored_document {
            let mut affected = capture
                .dirty_resources
                .iter()
                .filter_map(|resource| match resource {
                    Resource::Document(document) => Some(*document),
                    Resource::Manifest | Resource::Styles | Resource::Dictionary => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            affected.insert(document);
            request.checkpoint.affected_documents = affected.into_iter().collect();
        }
        let projection = documents.first().ok_or_else(|| {
            ProjectPersistenceError::Application("project has no documents".into())
        })?;
        let projection = CanonicalProjection::new(
            projection.document_id,
            projection.revision,
            projection.body.clone(),
            Vec::new(),
            Vec::new(),
            0,
        );
        let ticket = self.editor.submit_save(&projection, request)?;
        let acknowledgement = match ticket.wait() {
            Ok(acknowledgement) => acknowledgement,
            Err(error) => {
                self.editor
                    .mark_error(EditorPersistenceError::Save(error.clone()));
                return Err(error.into());
            }
        };

        let recovery_base = recovery_base_from_encoding(&encoding);
        self.editor.retire_recovery_through(&recovery_base)?;
        self.editor.acknowledge_save(&acknowledgement)?;
        {
            let mut canonical = self
                .canonical
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
            canonical.resources = encoding
                .resources
                .iter()
                .map(|(path, resource)| (path.clone(), resource.bytes.clone()))
                .collect();
            canonical.complete_resources = encoding
                .resources
                .iter()
                .map(|(path, resource)| {
                    (
                        path.clone(),
                        CanonicalResourceMetadata {
                            resource: resource.resource.clone(),
                            hash: resource.hash,
                        },
                    )
                })
                .collect();
            canonical.frontier = encoding.persistence_frontier.clone();
            canonical.paths = encoding.paths;
            canonical.retired_originals.clear();
        }
        *self
            .recovery_base
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)? = recovery_base;
        if let Some(document) = restored_document {
            let document = documents
                .into_iter()
                .find(|snapshot| snapshot.document_id == document)
                .expect("restored document was validated before persistence");
            self.commands
                .publish_restored_document(document, &capture)?;
        } else {
            self.commands.publish_restored_state(project, documents)?;
        }

        Ok(PersistenceSavedRevision {
            requested: persistence_revision(&acknowledgement.requested_revisions),
            written: persistence_revision(&acknowledgement.written_revisions),
            checkpoint: acknowledgement.checkpoint,
        })
    }

    pub fn create_named_snapshot(
        &self,
        name: String,
    ) -> Result<PersistenceSavedRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let name = SnapshotName::new(name)
            .map_err(|error| ProjectPersistenceError::History(error.to_string()))?;
        let (handle, _) =
            self.request_save_inner(PersistenceSaveKind::NamedSnapshot, Some(name))?;
        self.await_save(handle)
    }

    /// Restores only a live document's body and annotations. The current
    /// authored snapshot supplies every other saved resource, including
    /// unsaved writing and comments, and is published only after durability.
    pub fn restore_document_history(
        &self,
        document: DocumentId,
        plan: RestorePlan,
    ) -> Result<RestoredProjectRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if !self
            .pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .is_empty()
        {
            return Err(ProjectPersistenceError::OperationInProgress);
        }

        let mut current = self.commands.complete_authored_snapshot()?;
        let target = current
            .documents
            .iter_mut()
            .find(|snapshot| snapshot.document_id == document)
            .ok_or_else(|| {
                ProjectPersistenceError::History("the document is no longer in this project".into())
            })?;
        let resources = validated_restore_resources(&plan)?;
        let (_, _, frontier, bodies, comments) =
            decode_restored_project(current.project.id, &resources)?;
        target.body = bodies.get(&document).cloned().ok_or_else(|| {
            ProjectPersistenceError::History(
                "the document does not exist in this checkpoint".into(),
            )
        })?;
        target.comments = comments.get(&document).cloned().unwrap_or_default();
        target.revision = EditorRevision::from(
            target
                .revision
                .value()
                .max(
                    frontier
                        .document_revisions
                        .get(&document)
                        .copied()
                        .unwrap_or_default(),
                )
                .saturating_add(1),
        );
        let revision =
            self.persist_prepared_state(current.project, current.documents, Some(document))?;
        Ok(RestoredProjectRevision {
            source: plan.source(),
            revision,
        })
    }

    /// Applies a whole-project History plan through the ordinary atomic save
    /// coordinator. The restored state is decoded and validated before any
    /// write, and is published to queries only after canonical files and the
    /// matching restoration checkpoint are durable.
    pub fn restore_history(
        &self,
        plan: RestorePlan,
    ) -> Result<RestoredProjectRevision, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if !self
            .pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .is_empty()
        {
            return Err(ProjectPersistenceError::OperationInProgress);
        }

        let source = plan.source();
        let restored_resources = validated_restore_resources(&plan)?;
        let current = self.commands.complete_authored_snapshot()?;
        let current_project = current.project;
        let current_documents = current.documents;
        let (mut project, restored_paths, restored_frontier, restored_bodies, restored_comments) =
            decode_restored_project(current_project.id, &restored_resources)?;

        // Once the project has required the newer format, never make an old
        // writer eligible again merely by restoring an earlier checkpoint.
        project.continuity_enabled |= current_project.continuity_enabled;

        // Domain and document revisions remain monotonic even when authored
        // content comes from an older checkpoint.
        project.revision = current_project.revision.next();
        let current_revisions = current_documents
            .iter()
            .map(|snapshot| (snapshot.document_id, snapshot.revision))
            .collect::<BTreeMap<_, _>>();
        let current_visibility = current_documents
            .iter()
            .map(|snapshot| (snapshot.document_id, snapshot.visibility))
            .collect::<BTreeMap<_, _>>();
        let mut documents = restored_bodies
            .iter()
            .map(|(document, body)| {
                let historical = restored_frontier
                    .document_revisions
                    .get(document)
                    .copied()
                    .unwrap_or_default();
                let current = current_revisions
                    .get(document)
                    .copied()
                    .unwrap_or_default()
                    .value();
                DocumentSnapshot {
                    document_id: *document,
                    body: body.clone(),
                    comments: restored_comments.get(document).cloned().unwrap_or_default(),
                    revision: EditorRevision::from(historical.max(current).saturating_add(1)),
                    visibility: current_visibility
                        .get(document)
                        .copied()
                        .unwrap_or(crate::DocumentVisibility::Closed),
                }
            })
            .collect::<Vec<_>>();
        if !documents
            .iter()
            .any(|document| document.visibility == crate::DocumentVisibility::Open)
            && let Some(first) = documents.first_mut()
        {
            first.visibility = crate::DocumentVisibility::Open;
        }

        let recovery_project_revision = self
            .editor
            .frontier()
            .ok_or(ProjectPersistenceError::StateUnavailable)?
            .project_revision
            .next();
        let frontier = CanonicalPersistenceFrontier {
            recovery_project_revision: recovery_project_revision.value(),
            document_revisions: documents
                .iter()
                .map(|document| (document.document_id, document.revision.value()))
                .collect(),
            ..Default::default()
        };
        let current_paths = self
            .canonical
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .paths
            .clone();
        let mut encoding = ProjectFormatCodec::default().encode_domain_project_with_frontier(
            &project,
            &restored_bodies,
            &restored_resources,
            &current_paths,
            &frontier,
        )?;
        let mut deletions = encoding
            .deletions
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        deletions.extend(plan.deletions().iter().cloned());
        encoding.deletions = deletions.into_iter().collect();
        debug_assert_eq!(encoding.paths, restored_paths);

        let capture = self.commands.capture_save_request()?;
        let mut revisions = save_revisions(&capture, Some(&encoding));
        revisions.project_revision = project.revision;
        revisions.open_documents.clear();
        revisions.closed_resources.retain(|resource, _| {
            !matches!(
                resource,
                parchmint_project_format::ResourceId::DocumentById { .. }
            )
        });
        for document in &documents {
            match document.visibility {
                crate::DocumentVisibility::Open | crate::DocumentVisibility::Hidden => {
                    revisions.open_documents.insert(
                        document.document_id,
                        parchmint_recovery_api::DocumentRevision::from(document.revision.value()),
                    );
                }
                crate::DocumentVisibility::Closed => {
                    revisions.closed_resources.insert(
                        parchmint_project_format::ResourceId::DocumentById {
                            document_id: stable_id_text(document.document_id.as_bytes()),
                        },
                        ResourceRevision::from(document.revision.value()),
                    );
                }
            }
        }
        let request = materialize_save_request(
            PersistenceSaveKind::Restoration,
            None,
            &capture,
            revisions,
            &encoding,
        );
        let projection = documents
            .iter()
            .find(|document| {
                request
                    .revisions
                    .open_documents
                    .contains_key(&document.document_id)
            })
            .ok_or_else(|| {
                ProjectPersistenceError::History(
                    "restored project does not contain a document".to_owned(),
                )
            })?;
        let projection = CanonicalProjection::new(
            projection.document_id,
            projection.revision,
            projection.body.clone(),
            Vec::new(),
            Vec::new(),
            0,
        );
        let ticket = self.editor.submit_save(&projection, request)?;
        let acknowledgement = match ticket.wait() {
            Ok(acknowledgement) => acknowledgement,
            Err(error) => {
                self.editor
                    .mark_error(EditorPersistenceError::Save(error.clone()));
                return Err(error.into());
            }
        };

        let recovery_base = recovery_base_from_encoding(&encoding);
        self.editor.retire_recovery_through(&recovery_base)?;
        self.editor.acknowledge_save(&acknowledgement)?;
        {
            let mut canonical = self
                .canonical
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
            canonical.resources = encoding
                .resources
                .iter()
                .map(|(path, resource)| (path.clone(), resource.bytes.clone()))
                .collect();
            canonical.complete_resources = encoding
                .resources
                .iter()
                .map(|(path, resource)| {
                    (
                        path.clone(),
                        CanonicalResourceMetadata {
                            resource: resource.resource.clone(),
                            hash: resource.hash,
                        },
                    )
                })
                .collect();
            canonical.frontier = encoding.persistence_frontier.clone();
            canonical.paths = encoding.paths;
            canonical.retired_originals.clear();
        }
        *self
            .recovery_base
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)? = recovery_base;
        self.commands.publish_restored_state(project, documents)?;

        Ok(RestoredProjectRevision {
            source,
            revision: PersistenceSavedRevision {
                requested: persistence_revision(&acknowledgement.requested_revisions),
                written: persistence_revision(&acknowledgement.written_revisions),
                checkpoint: acknowledgement.checkpoint,
            },
        })
    }

    pub fn status(&self) -> PersistenceStatus {
        persistence_status(self.editor.status())
    }

    /// Captures the application edit generation before a remote operation.
    pub fn sync_generation(&self) -> Result<(u64, u64), ProjectPersistenceError> {
        self.commands.authored_generation().map_err(Into::into)
    }

    /// A stored adoption intent owns recovery of the project's canonical
    /// files when the write or ref replacement cannot finish this session.
    pub fn require_reopen_for_sync(&self) {
        self.synced_snapshot_needs_reopen
            .store(true, Ordering::Release);
    }

    fn lock_workflow(&self) -> Result<MutexGuard<'_, ()>, ProjectPersistenceError> {
        let workflow = self
            .workflow
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
        if self.synced_snapshot_needs_reopen.load(Ordering::Acquire) {
            return Err(ProjectPersistenceError::SyncedSnapshotNeedsReopen);
        }
        Ok(workflow)
    }

    /// Installs a validated exact checkpoint under the normal save workflow
    /// lock. The storage adapter journals its file and ref change inside
    /// `commit`. A pending save or any intervening edit keeps the live state
    /// and canonical files on this device intact.
    pub fn adopt_synced_snapshot(
        &self,
        generation: (u64, u64),
        plan: &RestorePlan,
        commit: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        if !self
            .pending_saves
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .is_empty()
            || !self
                .pending_recovery
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?
                .is_empty()
            || self.editor.status().recovery_isolation.is_some()
        {
            return Err(ProjectPersistenceError::OperationInProgress);
        }
        let resources = validated_restore_resources(plan)?;
        let current = self.commands.authored_snapshot()?;
        let (project, paths, frontier, bodies, comments) =
            decode_restored_project(current.project.id, &resources)?;
        let visibility: BTreeMap<_, _> = current
            .document_summaries
            .iter()
            .map(|summary| (summary.document_id, summary.visibility))
            .collect();
        let mut documents: Vec<_> = bodies
            .into_iter()
            .map(|(document_id, body)| DocumentSnapshot {
                document_id,
                body,
                comments: comments.get(&document_id).cloned().unwrap_or_default(),
                revision: EditorRevision::from(
                    frontier
                        .document_revisions
                        .get(&document_id)
                        .copied()
                        .unwrap_or_default(),
                ),
                visibility: visibility
                    .get(&document_id)
                    .copied()
                    .unwrap_or(crate::DocumentVisibility::Closed),
            })
            .collect();
        if !documents
            .iter()
            .any(|document| document.visibility == crate::DocumentVisibility::Open)
            && let Some(first) = documents.first_mut()
        {
            first.visibility = crate::DocumentVisibility::Open;
        }
        let complete_resources = canonical_resource_metadata(&resources, &paths, &frontier);
        let mut base = RecoveryBaseSnapshot {
            revisions: parchmint_recovery_api::RecoveryRevisionVector::new(
                ProjectRevision::from(frontier.recovery_project_revision),
                documents
                    .iter()
                    .map(|document| {
                        (
                            document.document_id,
                            parchmint_recovery_api::DocumentRevision::from(
                                document.revision.value(),
                            ),
                        )
                    })
                    .collect(),
            ),
            hashes: complete_resources
                .values()
                .map(|resource| (resource.resource.clone(), resource.hash))
                .collect(),
        };
        for (document, path) in &paths.documents {
            let document_id = stable_id_text(document.as_bytes());
            let annotations_path =
                CanonicalRelativePath::parse(format!("annotations/{document_id}.json"))?;
            let notes = resources.get(&annotations_path).map(Vec::as_slice);
            base.hashes.insert(
                parchmint_project_format::ResourceId::DocumentById { document_id },
                recovery_document_content_hash(&resources[path], notes),
            );
        }
        self.commands
            .replace_unmodified_project(generation, project, documents, || {
                let mut canonical = self
                    .canonical
                    .lock()
                    .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
                let mut previous_base = self
                    .recovery_base
                    .lock()
                    .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
                self.editor.retire_recovery_through(&previous_base)?;
                commit().map_err(ProjectPersistenceError::Save)?;
                self.editor.reset_synced_frontier(&base)?;
                *canonical = CanonicalState {
                    resources,
                    complete_resources,
                    paths,
                    frontier,
                    retired_originals: BTreeMap::new(),
                };
                *previous_base = base;
                Ok(())
            })
    }

    pub fn canonical_text(&self, path: &str) -> Result<Option<String>, ProjectPersistenceError> {
        let path = CanonicalRelativePath::parse(path)?;
        self.canonical
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .resources
            .get(&path)
            .map(|bytes| {
                String::from_utf8(bytes.clone()).map_err(|_| {
                    ProjectPersistenceError::Format(format!(
                        "canonical resource {} is not UTF-8",
                        path.as_str()
                    ))
                })
            })
            .transpose()
    }

    /// Returns the last durable, integrity-checked bytes of a source original.
    pub fn research_original_bytes(
        &self,
        source_id: ResearchSourceId,
    ) -> Result<Vec<u8>, ProjectPersistenceError> {
        let project = self.commands.project()?;
        let original = project.research_originals.get(&source_id).ok_or_else(|| {
            ProjectPersistenceError::Application("Research original is no longer available".into())
        })?;
        let canonical = self
            .canonical
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
        let path = canonical
            .paths
            .research_originals
            .get(&source_id)
            .ok_or_else(|| {
                ProjectPersistenceError::Application(
                    "Research original has not been saved yet".into(),
                )
            })?;
        let bytes = canonical.resources.get(path).ok_or_else(|| {
            ProjectPersistenceError::Application("Research original is unavailable".into())
        })?;
        if bytes.len() as u64 != original.byte_length
            || ContentHash::of_bytes(bytes).as_bytes() != &original.sha256
        {
            return Err(ProjectPersistenceError::Application(
                "Research original failed its integrity check".into(),
            ));
        }
        Ok(bytes.clone())
    }

    pub fn reconcile_recovery(&self) -> Result<PersistenceRecoveryState, ProjectPersistenceError> {
        let base = self
            .recovery_base
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .clone();
        let replay = self.editor.reconcile_recovery(base)?;
        let affected_documents = recovery_affected_documents(&replay);
        self.pending_recovery
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .clear();
        let acceptance = if replay.accepted.is_empty() {
            None
        } else {
            let mut next = self
                .next_handle
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
            let acceptance = RecoveryAcceptance(*next);
            *next = next.saturating_add(1);
            self.pending_recovery
                .lock()
                .map_err(|_| ProjectPersistenceError::StateUnavailable)?
                .insert(
                    acceptance,
                    PendingRecovery {
                        replay: replay.clone(),
                    },
                );
            Some(acceptance)
        };
        Ok(PersistenceRecoveryState {
            accepted_records: replay.accepted.len(),
            affected_documents,
            isolation: replay.isolation,
            acceptance,
        })
    }

    pub fn accept_recovery(
        &self,
        acceptance: RecoveryAcceptance,
    ) -> Result<PersistenceRecoveryState, ProjectPersistenceError> {
        let _workflow = self.lock_workflow()?;
        let mut pending_recovery = self
            .pending_recovery
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?;
        let pending = pending_recovery
            .get(&acceptance)
            .cloned()
            .ok_or(ProjectPersistenceError::UnknownRecoveryAcceptance)?;
        let projections = prepare_recovery_projections(&pending.replay)?;
        self.commands.accept_editor_projections(&projections)?;
        pending_recovery
            .remove(&acceptance)
            .expect("validated recovery acceptance remained pending during publication");
        Ok(PersistenceRecoveryState {
            accepted_records: pending.replay.accepted.len(),
            affected_documents: recovery_affected_documents(&pending.replay),
            isolation: pending.replay.isolation,
            acceptance: None,
        })
    }

    pub fn discard_recovery(
        &self,
        acceptance: RecoveryAcceptance,
    ) -> Result<PersistenceRecoveryState, ProjectPersistenceError> {
        let pending = self
            .pending_recovery
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .get(&acceptance)
            .cloned()
            .ok_or(ProjectPersistenceError::UnknownRecoveryAcceptance)?;
        let current = self.commands.complete_authored_snapshot()?;
        let current_project = current.project;
        let current_documents = current.documents;
        let canonical_resources = self
            .canonical
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .resources
            .clone();
        let (canonical_project, _, canonical_frontier, canonical_bodies, canonical_comments) =
            decode_restored_project(current_project.id, &canonical_resources)?;
        if canonical_project.revision != current_project.revision {
            return Err(ProjectPersistenceError::OperationInProgress);
        }
        let visibility = current_documents
            .into_iter()
            .map(|document| (document.document_id, document.visibility))
            .collect::<BTreeMap<_, _>>();
        let canonical_documents = canonical_bodies
            .into_iter()
            .map(|(document, body)| DocumentSnapshot {
                document_id: document,
                body,
                comments: canonical_comments
                    .get(&document)
                    .cloned()
                    .unwrap_or_default(),
                revision: EditorRevision::from(
                    canonical_frontier
                        .document_revisions
                        .get(&document)
                        .copied()
                        .unwrap_or_default(),
                ),
                visibility: visibility
                    .get(&document)
                    .copied()
                    .unwrap_or(crate::DocumentVisibility::Closed),
            })
            .collect::<Vec<_>>();
        let base = self
            .recovery_base
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .clone();
        self.editor
            .discard_reconciled_recovery(base.clone(), &pending.replay)?;
        self.pending_recovery
            .lock()
            .map_err(|_| ProjectPersistenceError::StateUnavailable)?
            .remove(&acceptance);
        self.commands
            .publish_restored_state(canonical_project, canonical_documents)?;
        let replay = self.editor.reconcile_recovery(base)?;
        Ok(PersistenceRecoveryState {
            accepted_records: replay.accepted.len(),
            affected_documents: recovery_affected_documents(&replay),
            isolation: replay.isolation,
            acceptance: None,
        })
    }
}

#[cfg(test)]
mod continuity_tests {
    use parchmint_domain::{ContinuityEvidence, DocumentId};

    #[test]
    fn evidence_context_must_resolve_once_in_the_complete_source() {
        let mut evidence = ContinuityEvidence {
            document: DocumentId::from_bytes([1; 16]),
            original: None,
            quote: "aa".into(),
            before: String::new(),
            after: String::new(),
            revision: 1,
            anchor: None,
        };
        assert!(!evidence.occurs_uniquely("aaa"));
        evidence.quote = "key".into();
        evidence.before = "the ".into();
        evidence.after = " is".into();
        assert!(evidence.occurs_uniquely("Mara has the key is here"));
        assert!(!evidence.occurs_uniquely("the key is here; the key is there"));
        let repeated = "🔑 key and the key is here";
        let first = repeated.find("key").unwrap();
        let second = repeated.rfind("key").unwrap();
        let first_scalar = repeated[..first].chars().count();
        let second_scalar = repeated[..second].chars().count();
        evidence.anchor = Some(format!("text:{first_scalar}:{}", first_scalar + 3));
        assert!(evidence.anchor_matches(repeated));
        assert!(evidence.occurs_uniquely(repeated));
        assert!(!evidence.matches_source(repeated));
        evidence.anchor = Some(format!("text:{second_scalar}:{}", second_scalar + 3));
        assert!(evidence.matches_source(repeated));
    }
}

fn recovery_affected_documents(replay: &RecoveryReplay) -> BTreeMap<DocumentId, EditorRevision> {
    let mut affected = BTreeMap::new();
    for batch in &replay.accepted {
        for (document, range) in &batch.documents {
            affected
                .entry(*document)
                .and_modify(|revision: &mut EditorRevision| {
                    *revision = (*revision).max(EditorRevision::from(range.last.value()));
                })
                .or_insert_with(|| EditorRevision::from(range.last.value()));
        }
    }
    affected
}

fn prepare_recovery_projections(
    replay: &RecoveryReplay,
) -> Result<Vec<CanonicalProjection>, ProjectPersistenceError> {
    let mut projections = Vec::new();
    for batch in &replay.accepted {
        let VersionedRecoveryPayload::V1(record) = &batch.payload;
        if batch.documents.is_empty() {
            return Err(invalid_recovery_payload(
                "a recovery batch must declare at least one document",
            ));
        }
        if record.operations.len() != batch.documents.len() {
            return Err(invalid_recovery_payload(
                "payload operations must match declared documents one-to-one",
            ));
        }
        if batch.result_hashes.len() != batch.documents.len() {
            return Err(invalid_recovery_payload(
                "result hashes must match declared documents one-to-one",
            ));
        }

        let mut operation_documents = BTreeSet::new();
        for operation in &record.operations {
            let object = operation.as_object().ok_or_else(|| {
                invalid_recovery_payload("each payload operation must be an object")
            })?;
            const FIELDS: [&str; 5] =
                ["kind", "document_id", "revision", "body", "annotations"];
            if object.len() != FIELDS.len()
                || FIELDS.iter().any(|field| !object.contains_key(*field))
            {
                return Err(invalid_recovery_payload(
                    "replace-document operations must contain exactly the supported fields",
                ));
            }
            if object.get("kind").and_then(serde_json::Value::as_str)
                != Some("replace-document")
            {
                return Err(invalid_recovery_payload(
                    "payload contains an unsupported recovery operation",
                ));
            }
            let document_text = object
                .get("document_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| invalid_recovery_payload("document ID must be a string"))?;
            let document_bytes = parchmint_domain::decode_stable_id(document_text)
                .ok_or_else(|| invalid_recovery_payload("document ID is invalid"))?;
            let document = DocumentId::from_bytes(document_bytes);
            if document_text != stable_id_text(document.as_bytes()) {
                return Err(invalid_recovery_payload(
                    "document ID must use its canonical encoding",
                ));
            }
            if !operation_documents.insert(document) {
                return Err(invalid_recovery_payload(
                    "payload contains a duplicate document operation",
                ));
            }
            let range = batch.documents.get(&document).ok_or_else(|| {
                invalid_recovery_payload("payload operation targets an undeclared document")
            })?;
            let revision = object
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| invalid_recovery_payload("document revision must be an integer"))?;
            if revision != range.last.value() {
                return Err(invalid_recovery_payload(
                    "payload revision must equal the declared terminal revision",
                ));
            }
            let body = object
                .get("body")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| invalid_recovery_payload("document body must be a string"))?;
            let annotation_value = object
                .get("annotations")
                .ok_or_else(|| invalid_recovery_payload("document annotations are required"))?;
            let annotation_json = serde_json::to_vec(annotation_value)
                .map_err(|error| invalid_recovery_payload(error.to_string()))?;
            let annotations = ProjectFormatCodec::default()
                .decode_annotations(&annotation_json)
                .map_err(|error| invalid_recovery_payload(error.to_string()))?;
            if annotations.document_id() != document_text {
                return Err(invalid_recovery_payload(
                    "annotation sidecar targets a different document",
                ));
            }
            let comments = annotations
                .typed_threads()
                .map_err(|error| invalid_recovery_payload(error.to_string()))?
                .into_iter()
                .map(CanonicalComment::from)
                .collect();
            let annotation_bytes = ProjectFormatCodec::default()
                .encode(&CanonicalResource::Annotations(annotations))
                .map_err(|error| invalid_recovery_payload(error.to_string()))?
                .bytes;
            let exact_resource = parchmint_project_format::ResourceId::DocumentById {
                document_id: document_text.to_owned(),
            };
            let expected_hash = batch.result_hashes.get(&exact_resource).or_else(|| {
                (batch.documents.len() == 1)
                    .then(|| {
                        batch
                            .result_hashes
                            .get(&parchmint_project_format::ResourceId::Document)
                    })
                    .flatten()
            });
            let expected_hash = expected_hash.ok_or_else(|| {
                invalid_recovery_payload("result hash targets a different resource")
            })?;
            let actual_hash =
                recovery_document_content_hash(body.as_bytes(), Some(&annotation_bytes));
            if &actual_hash != expected_hash {
                return Err(invalid_recovery_payload(
                    "payload content does not match its declared result hash",
                ));
            }
            projections.push(CanonicalProjection::new(
                document,
                EditorRevision::from(revision),
                body,
                comments,
                Vec::new(),
                0,
            ));
        }
        if operation_documents != batch.documents.keys().copied().collect() {
            return Err(invalid_recovery_payload(
                "payload operations must cover every declared document",
            ));
        }
    }
    Ok(projections)
}

fn invalid_recovery_payload(reason: impl Into<String>) -> ProjectPersistenceError {
    ProjectPersistenceError::Application(format!(
        "recovery payload failed validation: {}",
        reason.into()
    ))
}

pub(crate) struct PreparedDuplicate {
    pub(crate) project: Project,
    pub(crate) documents: Vec<DocumentSnapshot>,
    pub(crate) created_roots: Vec<NodeId>,
    pub(crate) node_ids: BTreeMap<NodeId, NodeId>,
    pub(crate) document_ids: BTreeMap<DocumentId, DocumentId>,
    pub(crate) source_ids: BTreeMap<ResearchSourceId, ResearchSourceId>,
}

pub(crate) fn prepare_duplicates(
    project: &Project,
    documents: &[DocumentSnapshot],
    request: &DuplicateSubtreesWorkflow,
) -> Result<PreparedDuplicate, ProjectPersistenceError> {
    let sources = normalized_copy_sources(project, &request.sources)?;
    if sources.is_empty() {
        return Err(ProjectPersistenceError::Application(
            "copy workflow requires at least one subtree root".to_owned(),
        ));
    }
    if sources.iter().any(|source| source.is_fixed_root()) {
        return Err(ProjectPersistenceError::Application(
            "fixed project roots cannot be copied".to_owned(),
        ));
    }
    if !project
        .nodes
        .get(request.parent)
        .is_some_and(|node| node.kind.can_have_children())
    {
        return Err(ProjectPersistenceError::Application(
            "copy destination is not a live container".to_owned(),
        ));
    }

    let mut preorder = Vec::new();
    for source in &sources {
        collect_subtree_ids(project, *source, &mut preorder);
    }
    let root_ordinals = sources
        .iter()
        .enumerate()
        .map(|(ordinal, source)| (*source, ordinal))
        .collect::<BTreeMap<_, _>>();
    let mut draft = project.clone();
    let mut node_ids = BTreeMap::new();
    let mut document_ids = BTreeMap::new();
    let mut reserved_nodes = std::collections::BTreeSet::new();
    let mut reserved_documents = std::collections::BTreeSet::new();
    for (ordinal, source_id) in preorder.iter().copied().enumerate() {
        let node = project
            .nodes
            .get(source_id)
            .expect("preorder source exists");
        let fresh_node = fresh_node_id(&draft, source_id, ordinal as u64, &reserved_nodes);
        reserved_nodes.insert(fresh_node);
        node_ids.insert(source_id, fresh_node);
        if let NodeKind::Document(document) = node.kind {
            let fresh_document =
                fresh_document_id(&draft, document, ordinal as u64, &reserved_documents);
            reserved_documents.insert(fresh_document);
            document_ids.insert(document, fresh_document);
        }
    }

    let mut duplicated_documents = Vec::new();
    for source_id in preorder {
        let source_node = project
            .nodes
            .get(source_id)
            .expect("preorder source exists");
        let fresh_node = node_ids[&source_id];
        let (parent, index) = if let Some(root_ordinal) = root_ordinals.get(&source_id) {
            (request.parent, request.index.saturating_add(*root_ordinal))
        } else {
            let source_parent = project
                .nodes
                .parent(source_id)
                .expect("non-root subtree child has a parent");
            let parent = node_ids[&source_parent];
            (parent, draft.nodes.children(parent).len())
        };
        let copied_title = match source_node.kind {
            NodeKind::Document(_) => format!("{} Copy", source_node.title),
            NodeKind::Group => source_node.title.clone(),
            NodeKind::Root(_) => unreachable!("fixed roots were rejected"),
        };
        let command = match source_node.kind {
            NodeKind::Group => {
                ProjectCommand::create_group(fresh_node, parent, index, copied_title.clone())
            }
            NodeKind::Document(document) => ProjectCommand::create_document(
                fresh_node,
                document_ids[&document],
                parent,
                index,
                copied_title.clone(),
            ),
            NodeKind::Root(_) => unreachable!("fixed roots were rejected"),
        };
        draft = apply_project_command(&draft, draft.revision, command)?.project;

        if !source_node.synopsis.is_empty() {
            draft = apply_project_command(
                &draft,
                draft.revision,
                ProjectCommand::set_synopsis(fresh_node, source_node.synopsis.clone()),
            )?
            .project;
        }
        if source_node.export_settings != Default::default() {
            draft = apply_project_command(
                &draft,
                draft.revision,
                ProjectCommand::set_node_export_settings(fresh_node, source_node.export_settings),
            )?
            .project;
        }
        let default_metadata = draft
            .nodes
            .get(fresh_node)
            .expect("created duplicate exists")
            .metadata
            .clone();
        for field in default_metadata
            .keys()
            .filter(|field| !source_node.metadata.contains_key(field))
        {
            draft = apply_project_command(
                &draft,
                draft.revision,
                ProjectCommand::set_metadata_value(fresh_node, *field, None),
            )?
            .project;
        }
        for (field, value) in &source_node.metadata {
            draft = apply_project_command(
                &draft,
                draft.revision,
                ProjectCommand::set_metadata_value(fresh_node, *field, Some(value.clone())),
            )?
            .project;
        }

        if let NodeKind::Document(source_document) = source_node.kind {
            let source_snapshot = documents
                .iter()
                .find(|document| document.document_id == source_document)
                .ok_or_else(|| {
                    ProjectPersistenceError::Application(
                        "copy source document body is unavailable".to_owned(),
                    )
                })?;
            duplicated_documents.push(DocumentSnapshot {
                document_id: document_ids[&source_document],
                body: ProjectFormatCodec::default()
                    .decode_document(source_snapshot.body.as_bytes())?
                    .append_copy_suffix_to_matching_title(&source_node.title, " Copy")
                    .as_html()
                    .to_owned(),
                comments: Vec::new(),
                revision: Default::default(),
                visibility: crate::DocumentVisibility::Closed,
            });
        }
    }

    let mut source_ids = BTreeMap::new();
    for (old_id, original) in &project.research_originals {
        let Some(new_document) = document_ids.get(&original.document).copied() else {
            continue;
        };
        let mut ordinal = 0_u64;
        let new_id = loop {
            let mut digest = Sha256::new();
            digest.update(b"parchmint research source copy v1\0");
            digest.update(old_id.as_bytes());
            digest.update(new_document.as_bytes());
            digest.update(ordinal.to_be_bytes());
            let hash = digest.finalize();
            let mut bytes = [0; 16];
            bytes.copy_from_slice(&hash[..16]);
            let candidate = ResearchSourceId::from_bytes(bytes);
            if !draft.research_originals.contains_key(&candidate) {
                break candidate;
            }
            ordinal = ordinal.saturating_add(1);
        };
        let mut copied = original.clone();
        copied.document = new_document;
        draft.research_originals.insert(new_id, copied);
        source_ids.insert(*old_id, new_id);
    }
    draft.validate()?;
    let mut all_documents = documents.to_vec();
    all_documents.extend(duplicated_documents);
    Ok(PreparedDuplicate {
        project: draft,
        documents: all_documents,
        created_roots: sources.iter().map(|source| node_ids[source]).collect(),
        node_ids,
        document_ids,
        source_ids,
    })
}

fn normalized_copy_sources(
    project: &Project,
    requested: &[NodeId],
) -> Result<Vec<NodeId>, ProjectPersistenceError> {
    normalized_subtree_roots(project, requested)
}

fn normalized_subtree_roots(
    project: &Project,
    requested: &[NodeId],
) -> Result<Vec<NodeId>, ProjectPersistenceError> {
    let requested = requested
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    for source in &requested {
        if !project.nodes.contains(*source) {
            return Err(ProjectPersistenceError::Application(
                "subtree source is stale".to_owned(),
            ));
        }
    }

    let mut visible_order = Vec::new();
    for root in [
        NodeId::manuscript_root(),
        NodeId::lore_root(),
        NodeId::research_root(),
        NodeId::unfiled_root(),
    ] {
        collect_subtree_ids(project, root, &mut visible_order);
    }
    Ok(visible_order
        .into_iter()
        .filter(|source| requested.contains(source))
        .filter(|source| {
            let mut parent = project.nodes.parent(*source);
            while let Some(ancestor) = parent {
                if requested.contains(&ancestor) {
                    return false;
                }
                parent = project.nodes.parent(ancestor);
            }
            true
        })
        .collect())
}

fn collect_subtree_ids(project: &Project, node: NodeId, output: &mut Vec<NodeId>) {
    output.push(node);
    for child in project.nodes.children(node) {
        collect_subtree_ids(project, *child, output);
    }
}

fn fresh_node_id(
    project: &Project,
    source: NodeId,
    ordinal: u64,
    reserved: &std::collections::BTreeSet<NodeId>,
) -> NodeId {
    for attempt in 1_u64.. {
        let mut digest = Sha256::new();
        digest.update(b"parchmint duplicate node\0");
        digest.update(project.id.as_bytes());
        digest.update(source.as_bytes());
        digest.update(project.revision.value().to_be_bytes());
        digest.update(ordinal.to_be_bytes());
        digest.update(attempt.to_be_bytes());
        let hash = digest.finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        let candidate = NodeId::from_bytes(bytes);
        let live = project.nodes.contains(candidate);
        let deleted = project
            .deleted
            .values()
            .flat_map(|tombstone| &tombstone.subtree)
            .any(|snapshot| snapshot.node.id == candidate);
        if !candidate.is_fixed_root() && !live && !deleted && !reserved.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("finite project cannot exhaust node identity space")
}

fn fresh_document_id(
    project: &Project,
    source: DocumentId,
    ordinal: u64,
    reserved: &std::collections::BTreeSet<DocumentId>,
) -> DocumentId {
    for attempt in 1_u64.. {
        let mut digest = Sha256::new();
        digest.update(b"parchmint duplicate document\0");
        digest.update(project.id.as_bytes());
        digest.update(source.as_bytes());
        digest.update(project.revision.value().to_be_bytes());
        digest.update(ordinal.to_be_bytes());
        digest.update(attempt.to_be_bytes());
        let hash = digest.finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        let candidate = DocumentId::from_bytes(bytes);
        let used = project.nodes.iter().any(|(_, node)| {
            matches!(node.kind, NodeKind::Document(document) if document == candidate)
        }) || project
            .deleted
            .values()
            .flat_map(|tombstone| &tombstone.subtree)
            .any(|snapshot| {
                matches!(snapshot.node.kind, NodeKind::Document(document) if document == candidate)
            });
        if !used && !reserved.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("finite project cannot exhaust document identity space")
}

fn validated_restore_resources(
    plan: &RestorePlan,
) -> Result<BTreeMap<CanonicalRelativePath, Vec<u8>>, ProjectPersistenceError> {
    let mut resources = BTreeMap::new();
    for write in &plan.writes().writes {
        let path = CanonicalRelativePath::parse(&write.path)?;
        let expected = plan.resources().get(&path).ok_or_else(|| {
            ProjectPersistenceError::History("restore write is absent from its manifest".into())
        })?;
        let actual = ContentHash::of_bytes(&write.bytes);
        if &actual != expected || resources.insert(path, write.bytes.clone()).is_some() {
            return Err(ProjectPersistenceError::History(
                "restore resources do not match their History manifest".into(),
            ));
        }
    }
    if resources.len() != plan.resources().len() {
        return Err(ProjectPersistenceError::History(
            "restore plan is not a complete resource set".into(),
        ));
    }
    Ok(resources)
}

type RestoredProjectDecode = (
    crate::Project,
    CanonicalProjectPathMap,
    CanonicalPersistenceFrontier,
    BTreeMap<DocumentId, String>,
    BTreeMap<DocumentId, Vec<CanonicalComment>>,
);

fn decode_restored_project(
    project_id: crate::ProjectId,
    resources: &BTreeMap<CanonicalRelativePath, Vec<u8>>,
) -> Result<RestoredProjectDecode, ProjectPersistenceError> {
    let codec = ProjectFormatCodec::default();
    let control = resources
        .get(&CanonicalRelativePath::parse(".parchmint/format-version")?)
        .ok_or_else(|| ProjectPersistenceError::History("format control is missing".into()))?;
    let version = codec.detect(control)?;
    let manifest = resources
        .get(&CanonicalRelativePath::parse("project.toml")?)
        .ok_or_else(|| ProjectPersistenceError::History("project manifest is missing".into()))?;
    let manifest = codec.decode_manifest(manifest)?;
    codec.validate_manifest_version(version, &manifest)?;
    let styles = resources
        .get(&CanonicalRelativePath::parse("styles.css")?)
        .map(|bytes| codec.decode_styles(bytes))
        .transpose()?;
    let (mut project, paths) = codec
        .decode_domain_project_with_styles(&manifest, styles.as_ref(), project_id)?
        .ok_or_else(|| {
            ProjectPersistenceError::History(
                "checkpoint predates the canonical project structure extension".into(),
            )
        })?;
    let frontier = codec.decode_persistence_frontier(&manifest)?;
    codec.validate_research_originals(&project, &paths, resources)?;
    if let Some(dictionary) = resources.get(&CanonicalRelativePath::parse("dictionary.txt")?) {
        let dictionary = codec.decode_dictionary(dictionary)?;
        project.dictionary = Default::default();
        for entry in dictionary.entries() {
            project
                .dictionary
                .insert(entry)
                .map_err(|error| ProjectPersistenceError::Format(error.to_string()))?;
        }
    }
    let mut comments = BTreeMap::new();
    for document in paths.documents.keys() {
        let path = CanonicalRelativePath::parse(format!(
            "annotations/{}.json",
            stable_id_text(document.as_bytes())
        ))?;
        let threads = match resources.get(&path) {
            Some(bytes) => codec
                .decode_annotations(bytes)?
                .typed_threads()?
                .into_iter()
                .map(CanonicalComment::from)
                .collect(),
            None => Vec::new(),
        };
        comments.insert(*document, threads);
    }
    let bodies = paths
        .documents
        .iter()
        .map(|(document, path)| {
            let bytes = resources.get(path).ok_or_else(|| {
                ProjectPersistenceError::History(format!(
                    "restored document is missing: {}",
                    path.as_str()
                ))
            })?;
            let body = codec.decode_document(bytes)?.as_html().to_owned();
            Ok((*document, body))
        })
        .collect::<Result<BTreeMap<_, _>, ProjectPersistenceError>>()?;
    Ok((project, paths, frontier, bodies, comments))
}

fn canonical_frontier(
    resources: &BTreeMap<CanonicalRelativePath, Vec<u8>>,
) -> Result<CanonicalPersistenceFrontier, ProjectPersistenceError> {
    let path = CanonicalRelativePath::parse("project.toml")?;
    let Some(manifest) = resources.get(&path) else {
        return Ok(CanonicalPersistenceFrontier::default());
    };
    let codec = ProjectFormatCodec::default();
    let manifest = codec.decode_manifest(manifest)?;
    codec
        .decode_persistence_frontier(&manifest)
        .map_err(Into::into)
}

fn canonical_resource_metadata(
    resources: &BTreeMap<CanonicalRelativePath, Vec<u8>>,
    paths: &CanonicalProjectPathMap,
    frontier: &CanonicalPersistenceFrontier,
) -> BTreeMap<CanonicalRelativePath, CanonicalResourceMetadata> {
    let mut metadata = resources
        .iter()
        .map(|(path, bytes)| {
            let resource = if let Some(source_id) = path.research_original_id() {
                parchmint_project_format::ResourceId::ResearchOriginal {
                    source_id: source_id.to_owned(),
                }
            } else {
                match path.as_str() {
                    ".parchmint/format-version" => {
                        parchmint_project_format::ResourceId::FormatControl
                    }
                    "project.toml" => parchmint_project_format::ResourceId::Manifest,
                    "styles.css" => parchmint_project_format::ResourceId::Styles,
                    "dictionary.txt" => parchmint_project_format::ResourceId::Dictionary,
                    path if path.starts_with("annotations/") && path.ends_with(".json") => {
                        parchmint_project_format::ResourceId::Annotations {
                            document_id: path
                                .trim_start_matches("annotations/")
                                .trim_end_matches(".json")
                                .to_owned(),
                        }
                    }
                    _ => parchmint_project_format::ResourceId::Document,
                }
            };
            (
                path.clone(),
                CanonicalResourceMetadata {
                    resource,
                    hash: ContentHash::of_bytes(bytes),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    for (document, path) in &paths.documents {
        if let Some(summary) = frontier.document_summaries.get(document) {
            metadata.insert(
                path.clone(),
                CanonicalResourceMetadata {
                    resource: parchmint_project_format::ResourceId::DocumentById {
                        document_id: stable_id_text(document.as_bytes()),
                    },
                    hash: summary.content_hash,
                },
            );
        }
    }
    metadata
}

fn patch_from_encoding(encoding: CanonicalProjectEncoding) -> CanonicalProjectPatch {
    CanonicalProjectPatch {
        complete_resources: encoding
            .resources
            .iter()
            .map(|(path, resource)| {
                (
                    path.clone(),
                    CanonicalResourceMetadata {
                        resource: resource.resource.clone(),
                        hash: resource.hash,
                    },
                )
            })
            .collect(),
        resources: encoding.resources,
        paths: encoding.paths,
        persistence_frontier: encoding.persistence_frontier,
        deletions: encoding.deletions,
    }
}

fn recovery_base_from_encoding(encoding: &CanonicalProjectEncoding) -> RecoveryBaseSnapshot {
    let mut hashes = encoding
        .resources
        .values()
        .map(|resource| (resource.resource.clone(), resource.hash))
        .collect::<BTreeMap<_, _>>();
    for document in encoding.resources.values() {
        let parchmint_project_format::ResourceId::DocumentById { document_id } = &document.resource
        else {
            continue;
        };
        let annotations = encoding.resources.values().find_map(|resource| {
            matches!(
                &resource.resource,
                parchmint_project_format::ResourceId::Annotations {
                    document_id: candidate
                } if candidate == document_id
            )
            .then_some(resource.bytes.as_slice())
        });
        hashes.insert(
            document.resource.clone(),
            recovery_document_content_hash(&document.bytes, annotations),
        );
    }
    RecoveryBaseSnapshot {
        revisions: parchmint_recovery_api::RecoveryRevisionVector::new(
            ProjectRevision::from(encoding.persistence_frontier.recovery_project_revision),
            encoding
                .persistence_frontier
                .document_revisions
                .iter()
                .map(|(document, revision)| {
                    (
                        *document,
                        parchmint_recovery_api::DocumentRevision::from(*revision),
                    )
                })
                .collect(),
        ),
        hashes,
    }
}

fn recovery_base_from_patch(
    previous: &RecoveryBaseSnapshot,
    patch: &CanonicalProjectPatch,
) -> RecoveryBaseSnapshot {
    let retained = patch
        .complete_resources
        .values()
        .map(|resource| resource.resource.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let mut hashes = previous.hashes.clone();
    hashes.retain(|resource, _| retained.contains(resource));
    for resource in patch.resources.values() {
        if !matches!(
            resource.resource,
            parchmint_project_format::ResourceId::DocumentById { .. }
        ) {
            hashes.insert(resource.resource.clone(), resource.hash);
        }
    }
    for document in patch.resources.values() {
        let parchmint_project_format::ResourceId::DocumentById { document_id } = &document.resource
        else {
            continue;
        };
        let annotations = patch.resources.values().find_map(|resource| {
            matches!(
                &resource.resource,
                parchmint_project_format::ResourceId::Annotations {
                    document_id: candidate
                } if candidate == document_id
            )
            .then_some(resource.bytes.as_slice())
        });
        hashes.insert(
            document.resource.clone(),
            recovery_document_content_hash(&document.bytes, annotations),
        );
    }
    RecoveryBaseSnapshot {
        revisions: parchmint_recovery_api::RecoveryRevisionVector::new(
            ProjectRevision::from(patch.persistence_frontier.recovery_project_revision),
            patch
                .persistence_frontier
                .document_revisions
                .iter()
                .map(|(document, revision)| {
                    (
                        *document,
                        parchmint_recovery_api::DocumentRevision::from(*revision),
                    )
                })
                .collect(),
        ),
        hashes,
    }
}

fn recovery_document_content_hash(body: &[u8], annotations: Option<&[u8]>) -> ContentHash {
    let mut digest = Sha256::new();
    digest.update(b"parchmint recovery document v1\0");
    digest.update((body.len() as u64).to_be_bytes());
    digest.update(body);
    match annotations {
        Some(annotations) => {
            digest.update([1]);
            digest.update((annotations.len() as u64).to_be_bytes());
            digest.update(annotations);
        }
        None => digest.update([0]),
    }
    ContentHash::from_bytes(digest.finalize().into())
}

fn save_revisions(
    capture: &RevisionedSaveRequest,
    encoding: Option<&CanonicalProjectEncoding>,
) -> SaveRevisionVector {
    let mut closed_resources = capture
        .closed_documents
        .iter()
        .map(|(document, revision)| {
            (
                parchmint_project_format::ResourceId::DocumentById {
                    document_id: stable_id_text(document.as_bytes()),
                },
                ResourceRevision::from(revision.value()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for resource in capture.dirty_resources.iter() {
        match resource {
            Resource::Manifest => {
                closed_resources.insert(
                    parchmint_project_format::ResourceId::Manifest,
                    ResourceRevision::from(capture.project_revision.value()),
                );
            }
            Resource::Styles => {
                closed_resources.insert(
                    parchmint_project_format::ResourceId::Styles,
                    ResourceRevision::from(capture.project_revision.value()),
                );
            }
            Resource::Dictionary => {
                closed_resources.insert(
                    parchmint_project_format::ResourceId::Dictionary,
                    ResourceRevision::from(capture.project_revision.value()),
                );
            }
            Resource::Document(_) => {}
        }
    }
    let canonical_hashes = encoding.map_or_else(BTreeMap::new, |encoding| {
        encoding
            .resources
            .values()
            .map(|resource| (resource.resource.clone(), resource.hash))
            .collect()
    });
    SaveRevisionVector {
        project_revision: capture.project_revision,
        open_documents: capture
            .open_documents
            .iter()
            .map(|(document, revision)| {
                (
                    *document,
                    parchmint_recovery_api::DocumentRevision::from(revision.value()),
                )
            })
            .collect(),
        closed_resources,
        canonical_hashes,
        generation: SaveGeneration::from(capture.generation),
    }
}

fn save_revisions_from_patch(
    capture: &RevisionedSaveRequest,
    patch: &CanonicalProjectPatch,
) -> SaveRevisionVector {
    let mut revisions = save_revisions(capture, None);
    revisions.canonical_hashes = patch
        .complete_resources
        .values()
        .map(|resource| (resource.resource.clone(), resource.hash))
        .collect();
    revisions
}

fn materialize_patch_save_request(
    kind: PersistenceSaveKind,
    name: Option<SnapshotName>,
    capture: &RevisionedSaveRequest,
    revisions: SaveRevisionVector,
    patch: &CanonicalProjectPatch,
) -> SaveRequest {
    let writes = AtomicWritePlan::with_deletions(
        patch
            .resources
            .values()
            .map(|resource| StagedResource {
                path: resource.path.as_str().to_owned(),
                bytes: resource.bytes.clone(),
            })
            .collect(),
        patch
            .deletions
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect(),
    );
    let resources = patch
        .complete_resources
        .iter()
        .map(|(path, resource)| (path.clone(), resource.hash))
        .collect();
    let category = match kind {
        PersistenceSaveKind::Autosave => CheckpointCategory::Autosave,
        PersistenceSaveKind::Structural => CheckpointCategory::StructuralChange,
        PersistenceSaveKind::Restoration => CheckpointCategory::Restoration,
        PersistenceSaveKind::NamedSnapshot => CheckpointCategory::NamedSnapshot,
        PersistenceSaveKind::Explicit | PersistenceSaveKind::Final => {
            CheckpointCategory::ExplicitSave
        }
    };
    let priority = match kind {
        PersistenceSaveKind::Autosave => SavePriority::Autosave,
        PersistenceSaveKind::Structural => SavePriority::Structural,
        PersistenceSaveKind::Explicit => SavePriority::Explicit,
        PersistenceSaveKind::Final => SavePriority::Close,
        PersistenceSaveKind::Restoration | PersistenceSaveKind::NamedSnapshot => {
            SavePriority::Explicit
        }
    };
    let affected_documents = if kind == PersistenceSaveKind::Restoration {
        patch
            .persistence_frontier
            .document_revisions
            .keys()
            .copied()
            .collect()
    } else {
        capture
            .dirty_resources
            .iter()
            .filter_map(|resource| match resource {
                Resource::Document(document) => Some(*document),
                Resource::Manifest | Resource::Styles | Resource::Dictionary => None,
            })
            .collect()
    };
    let checkpoint = CheckpointInput {
        intent_hash: checkpoint_patch_intent_hash(kind, capture, patch),
        resources,
        category,
        affected_documents,
        name,
        recorded_at_unix_millis: current_unix_millis(),
    };
    SaveRequest::new(revisions, writes, checkpoint, priority)
}

fn checkpoint_patch_intent_hash(
    kind: PersistenceSaveKind,
    capture: &RevisionedSaveRequest,
    patch: &CanonicalProjectPatch,
) -> CheckpointIntentHash {
    let mut digest = Sha256::new();
    digest.update(capture.project_id.as_bytes());
    digest.update(capture.generation.to_be_bytes());
    digest.update([kind as u8]);
    for (path, resource) in &patch.complete_resources {
        digest.update(path.as_str().as_bytes());
        digest.update(resource.hash.as_bytes());
    }
    for path in &patch.deletions {
        digest.update(b"delete\0");
        digest.update(path.as_str().as_bytes());
    }
    CheckpointIntentHash::from_bytes(digest.finalize().into())
}

fn materialize_save_request(
    kind: PersistenceSaveKind,
    name: Option<SnapshotName>,
    capture: &RevisionedSaveRequest,
    revisions: SaveRevisionVector,
    encoding: &CanonicalProjectEncoding,
) -> SaveRequest {
    let writes = AtomicWritePlan::with_deletions(
        encoding
            .resources
            .values()
            .map(|resource| StagedResource {
                path: resource.path.as_str().to_owned(),
                bytes: resource.bytes.clone(),
            })
            .collect(),
        encoding
            .deletions
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect(),
    );
    let resources = encoding
        .resources
        .iter()
        .map(|(path, resource)| (path.clone(), resource.hash))
        .collect();
    let category = match kind {
        PersistenceSaveKind::Autosave => CheckpointCategory::Autosave,
        PersistenceSaveKind::Structural => CheckpointCategory::StructuralChange,
        PersistenceSaveKind::Restoration => CheckpointCategory::Restoration,
        PersistenceSaveKind::NamedSnapshot => CheckpointCategory::NamedSnapshot,
        PersistenceSaveKind::Explicit | PersistenceSaveKind::Final => {
            CheckpointCategory::ExplicitSave
        }
    };
    let priority = match kind {
        PersistenceSaveKind::Autosave => SavePriority::Autosave,
        PersistenceSaveKind::Structural => SavePriority::Structural,
        PersistenceSaveKind::Explicit => SavePriority::Explicit,
        PersistenceSaveKind::Final => SavePriority::Close,
        PersistenceSaveKind::Restoration => SavePriority::Explicit,
        PersistenceSaveKind::NamedSnapshot => SavePriority::Explicit,
    };
    let affected_documents = if kind == PersistenceSaveKind::Restoration {
        encoding
            .persistence_frontier
            .document_revisions
            .keys()
            .copied()
            .collect()
    } else {
        capture
            .dirty_resources
            .iter()
            .filter_map(|resource| match resource {
                Resource::Document(document) => Some(*document),
                Resource::Manifest | Resource::Styles | Resource::Dictionary => None,
            })
            .collect()
    };
    let checkpoint = CheckpointInput {
        intent_hash: checkpoint_intent_hash(kind, capture, encoding),
        resources,
        category,
        affected_documents,
        name,
        recorded_at_unix_millis: current_unix_millis(),
    };
    SaveRequest::new(revisions, writes, checkpoint, priority)
}

fn current_unix_millis() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

fn checkpoint_intent_hash(
    kind: PersistenceSaveKind,
    capture: &RevisionedSaveRequest,
    encoding: &CanonicalProjectEncoding,
) -> CheckpointIntentHash {
    let mut digest = Sha256::new();
    digest.update(capture.project_id.as_bytes());
    digest.update(capture.generation.to_be_bytes());
    digest.update([kind as u8]);
    for (path, resource) in &encoding.resources {
        digest.update(path.as_str().as_bytes());
        digest.update(resource.hash.as_bytes());
    }
    for path in &encoding.deletions {
        digest.update(b"delete\0");
        digest.update(path.as_str().as_bytes());
    }
    CheckpointIntentHash::from_bytes(digest.finalize().into())
}

fn persistence_revision(revisions: &SaveRevisionVector) -> PersistenceRevision {
    let mut documents = revisions
        .open_documents
        .iter()
        .map(|(document, revision)| (*document, EditorRevision::from(revision.value())))
        .collect::<BTreeMap<_, _>>();
    for (resource, revision) in &revisions.closed_resources {
        if let parchmint_project_format::ResourceId::DocumentById { document_id } = resource
            && let Ok(id) = parse_stable_id(document_id)
        {
            documents.insert(
                DocumentId::from_bytes(id),
                EditorRevision::from(revision.value()),
            );
        }
    }
    PersistenceRevision {
        project_revision: revisions.project_revision,
        documents,
        generation: revisions.generation.value(),
    }
}

fn persistence_status(status: EditorPersistenceStatus) -> PersistenceStatus {
    PersistenceStatus {
        state: status.state,
        requested: status.requested.as_ref().map(persistence_revision),
        active: status.active.as_ref().map(persistence_revision),
        saved_through: status.saved_through.as_ref().map(persistence_revision),
        recovery_retained_records: status.recovery_retained_records,
        error: status.error.map(|error| error.to_string()),
    }
}

fn parse_stable_id(value: &str) -> Result<[u8; 16], ProjectPersistenceError> {
    parchmint_domain::decode_stable_id(value)
        .ok_or(ProjectPersistenceError::UnknownRecoveryAcceptance)
}

#[cfg(test)]
mod research_original_tests {
    use super::*;

    #[test]
    fn metadata_keeps_an_original_distinct_from_document_content() {
        let path =
            CanonicalRelativePath::parse("research/originals/0123456789abcdef0123456789abcdef.bin")
                .unwrap();
        let bytes = b"\0\xff\r\n".to_vec();
        let metadata = canonical_resource_metadata(
            &BTreeMap::from([(path.clone(), bytes.clone())]),
            &CanonicalProjectPathMap::default(),
            &CanonicalPersistenceFrontier::default(),
        );
        assert_eq!(
            metadata[&path].resource,
            parchmint_project_format::ResourceId::ResearchOriginal {
                source_id: "0123456789abcdef0123456789abcdef".into(),
            }
        );
        assert_eq!(metadata[&path].hash, ContentHash::of_bytes(&bytes));
    }
}
