//! Git-independent contracts for complete ParchMint project History.
//!
//! A History implementation stores immutable checkpoints of the canonical
//! project resource set.  Restoring a checkpoint only returns a complete
//! write plan; the normal save path applies that plan and records a new
//! restoration checkpoint, so existing History is never rewound.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
};

pub use parchmint_domain::{CheckpointId, DocumentId};
pub use parchmint_project_format::{CanonicalRelativePath, ContentHash};
pub use parchmint_project_repository::{AtomicWritePlan, ProjectRootCapability, StagedResource};

/// A stable, opaque key for a completed save attempt.
///
/// Retrying the same intent with the same complete resource set must return
/// the checkpoint ID first returned for that intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckpointIntentHash([u8; 32]);

impl CheckpointIntentHash {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// The user-visible reason a checkpoint was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointCategory {
    Autosave,
    ExplicitSave,
    StructuralChange,
    NamedSnapshot,
    Restoration,
    Combined,
}

/// The published tip and the independent draft that a resolution preserves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointOriginals {
    pub published: CheckpointId,
    pub draft: CheckpointId,
}

/// A non-empty name supplied for a [`CheckpointCategory::NamedSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SnapshotName(String);

impl SnapshotName {
    pub fn new(name: impl Into<String>) -> Result<Self, HistoryError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(HistoryError::InvalidInput {
                field: "snapshot name",
                reason: "must not be empty",
            });
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The complete, already-written canonical project state to checkpoint.
///
/// `resources` is keyed by canonical relative path so documents and their
/// annotation sidecars remain individually identifiable.  It contains only
/// project resources; recovery, caches, workspace state, and global settings
/// are outside History.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointInput {
    pub intent_hash: CheckpointIntentHash,
    pub resources: BTreeMap<CanonicalRelativePath, ContentHash>,
    pub category: CheckpointCategory,
    pub affected_documents: Vec<DocumentId>,
    pub name: Option<SnapshotName>,
    /// The wall-clock instant at which ParchMint made the checkpoint request.
    ///
    /// This is optional so providers can continue to read projects created by
    /// older clients that did not persist display time. It is presentation
    /// metadata only; it never participates in checkpoint identity.
    pub recorded_at_unix_millis: Option<u64>,
}

impl CheckpointInput {
    pub fn validate(&self) -> Result<(), HistoryError> {
        match (self.category, self.name.as_ref()) {
            (CheckpointCategory::NamedSnapshot, None) => Err(HistoryError::InvalidInput {
                field: "name",
                reason: "named snapshots require a name",
            }),
            (CheckpointCategory::NamedSnapshot, Some(_)) | (_, None) => Ok(()),
            (_, Some(_)) => Err(HistoryError::InvalidInput {
                field: "name",
                reason: "only named snapshots may have a name",
            }),
        }
    }
}

/// An opaque continuation token returned by [`HistoryStore::list`].
///
/// Callers must return it unchanged with the same query filter.  Implementors
/// reject cursors that do not belong to their History or query.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HistoryCursor(String);

impl HistoryCursor {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One newest-first page request over the immutable History sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPageQuery {
    pub cursor: Option<HistoryCursor>,
    pub limit: usize,
    /// Includes changes affecting this document and all named milestones.
    pub affected_document: Option<DocumentId>,
}

impl HistoryPageQuery {
    pub fn newest_first(limit: usize) -> Self {
        Self {
            cursor: None,
            limit,
            affected_document: None,
        }
    }

    pub fn validate(&self) -> Result<(), HistoryError> {
        if self.limit == 0 {
            return Err(HistoryError::InvalidInput {
                field: "page limit",
                reason: "must be greater than zero",
            });
        }
        Ok(())
    }
}

/// Metadata displayed while browsing History.
///
/// `sequence` increases as checkpoints are appended.  List pages always
/// return summaries in descending sequence order, including when filtered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSummary {
    pub id: CheckpointId,
    pub sequence: u64,
    pub category: CheckpointCategory,
    pub affected_documents: Vec<DocumentId>,
    pub name: Option<SnapshotName>,
    /// The persisted wall-clock instant for timeline grouping and display.
    /// Older checkpoints may not have this metadata.
    pub recorded_at_unix_millis: Option<u64>,
}

/// A stable newest-first page of checkpoint summaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    pub checkpoints: Vec<CheckpointSummary>,
    pub next_cursor: Option<HistoryCursor>,
}

/// The complete resource manifest for a checkpoint preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPreview {
    pub checkpoint: CheckpointSummary,
    pub resources: BTreeMap<CanonicalRelativePath, ContentHash>,
}

/// The resource paths needed to locate one checkpoint document without
/// materializing hashes for every file in a large project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotResourcePaths {
    pub checkpoint: CheckpointSummary,
    pub resource_paths: Vec<CanonicalRelativePath>,
}

/// Immutable bytes for one exact canonical resource in one checkpoint.
///
/// Implementations verify `content_hash` against `bytes` before returning so
/// read-only History consumers never render corrupt or current-project data in
/// place of checkpoint content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointResource {
    pub checkpoint: CheckpointId,
    pub path: CanonicalRelativePath,
    pub content_hash: ContentHash,
    pub bytes: Vec<u8>,
}

/// All canonical files to write when restoring one checkpoint.
///
/// The plan is intentionally whole-project: it never represents a
/// document-only restore.  Applying it is the responsibility of the normal
/// save path, which records a later restoration checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    source: CheckpointId,
    resources: BTreeMap<CanonicalRelativePath, ContentHash>,
    writes: AtomicWritePlan,
    deletions: Vec<CanonicalRelativePath>,
}

impl RestorePlan {
    pub fn new(
        source: CheckpointId,
        resources: BTreeMap<CanonicalRelativePath, ContentHash>,
        writes: AtomicWritePlan,
    ) -> Result<Self, HistoryError> {
        Self::complete(source, resources, writes, Vec::new())
    }

    /// Builds a whole-project restore, including canonical resources that the
    /// normal save path must remove because they are absent from the source.
    pub fn complete(
        source: CheckpointId,
        resources: BTreeMap<CanonicalRelativePath, ContentHash>,
        writes: AtomicWritePlan,
        deletions: Vec<CanonicalRelativePath>,
    ) -> Result<Self, HistoryError> {
        let write_paths: Result<BTreeSet<_>, _> = writes
            .writes
            .iter()
            .map(|write| {
                CanonicalRelativePath::parse(&write.path).map_err(|_| HistoryError::InvalidInput {
                    field: "restore write path",
                    reason: "must be a canonical project-relative path",
                })
            })
            .collect();
        let write_paths = write_paths?;
        if write_paths.len() != writes.writes.len() || !write_paths.iter().eq(resources.keys()) {
            return Err(HistoryError::InvalidInput {
                field: "restore writes",
                reason: "must contain exactly the checkpoint resource set",
            });
        }
        let deletion_paths: BTreeSet<_> = deletions.iter().cloned().collect();
        if deletion_paths.len() != deletions.len()
            || deletion_paths
                .iter()
                .any(|path| resources.contains_key(path))
        {
            return Err(HistoryError::InvalidInput {
                field: "restore deletions",
                reason: "must be unique and absent from the checkpoint resource set",
            });
        }
        Ok(Self {
            source,
            resources,
            writes,
            deletions,
        })
    }

    pub const fn source(&self) -> CheckpointId {
        self.source
    }

    pub fn resources(&self) -> &BTreeMap<CanonicalRelativePath, ContentHash> {
        &self.resources
    }

    pub fn writes(&self) -> &AtomicWritePlan {
        &self.writes
    }

    pub fn deletions(&self) -> &[CanonicalRelativePath] {
        &self.deletions
    }
}

/// The successful result of opening or creating project History.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryState {
    pub project: ProjectRootCapability,
    pub checkpoint_count: usize,
}

/// Whether an explicit user action can replace unavailable History.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryReinitializeAvailability {
    /// No History exists, or an app-managed damaged store can be preserved.
    Ready { preserves_existing: bool },
    /// The current History is healthy and must not be replaced.
    NotNeeded,
    /// The implementation cannot prove that replacement is safe.
    Blocked { reason: String },
}

/// The new empty History store and any preserved damaged-store location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryReinitializeReport {
    pub state: HistoryState,
    pub preserved_history: Option<String>,
}

/// The result of a non-mutating History integrity pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryIntegrityReport {
    pub checked_checkpoints: usize,
}

/// A bounded amount of low-priority History maintenance work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintenanceBudget {
    pub max_objects: usize,
}

impl MaintenanceBudget {
    pub const fn new(max_objects: usize) -> Self {
        Self { max_objects }
    }
}

/// The retained History and work completed by one maintenance pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub checked_objects: usize,
    pub retained_checkpoints: usize,
}

/// A History failure that leaves the current canonical project files alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryError {
    MissingHistory,
    CorruptHistory {
        reason: String,
    },
    UnknownCheckpoint {
        checkpoint: CheckpointId,
    },
    UnknownResource {
        checkpoint: CheckpointId,
        path: CanonicalRelativePath,
    },
    InvalidCursor,
    InvalidInput {
        field: &'static str,
        reason: &'static str,
    },
    Storage {
        operation: &'static str,
        reason: String,
    },
}

impl fmt::Display for HistoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHistory => formatter.write_str("project History is missing"),
            Self::CorruptHistory { reason } => {
                write!(formatter, "project History is corrupt: {reason}")
            }
            Self::UnknownCheckpoint { checkpoint } => {
                write!(formatter, "unknown History checkpoint {checkpoint:?}")
            }
            Self::UnknownResource { checkpoint, path } => write!(
                formatter,
                "History checkpoint {checkpoint:?} has no resource {}",
                path.as_str()
            ),
            Self::InvalidCursor => formatter.write_str("invalid History page cursor"),
            Self::InvalidInput { field, reason } => {
                write!(formatter, "invalid History {field}: {reason}")
            }
            Self::Storage { operation, reason } => {
                write!(formatter, "History {operation} failed: {reason}")
            }
        }
    }
}

impl Error for HistoryError {}

/// Storage for an append-only sequence of complete project checkpoints.
///
/// Implementations must validate every checkpoint's canonical resource set,
/// return the original ID for an identical checkpoint intent retry, and keep
/// errors isolated from current-project reads.  `restore` returns data only;
/// it cannot move, rewrite, or delete existing History.
pub trait HistoryStore: Send + Sync {
    fn initialize(&self, project: ProjectRootCapability) -> Result<HistoryState, HistoryError>;
    /// Reports whether an explicit recovery action is safe without changing files.
    fn reinitialize_availability(&self) -> Result<HistoryReinitializeAvailability, HistoryError> {
        Ok(HistoryReinitializeAvailability::Blocked {
            reason: "this History provider does not support reinitialization".into(),
        })
    }
    /// Replaces unavailable History with an empty store.
    ///
    /// The next normal save checkpoints the current canonical project state.
    fn reinitialize(
        &self,
        _project: ProjectRootCapability,
    ) -> Result<HistoryReinitializeReport, HistoryError> {
        Err(HistoryError::InvalidInput {
            field: "History reinitialization",
            reason: "is not supported by this History provider",
        })
    }
    fn checkpoint(&self, input: CheckpointInput) -> Result<CheckpointId, HistoryError>;
    /// Records a resolution with both originals, including when its resources
    /// match one original. The current tip must be one of the two originals.
    fn checkpoint_combined(
        &self,
        _input: CheckpointInput,
        _originals: CheckpointOriginals,
    ) -> Result<CheckpointId, HistoryError> {
        Err(HistoryError::InvalidInput {
            field: "combined checkpoint",
            reason: "is not supported by this History provider",
        })
    }
    /// Returns both exact originals in publication order for a resolution.
    fn originals(
        &self,
        _checkpoint: CheckpointId,
    ) -> Result<Option<CheckpointOriginals>, HistoryError> {
        Ok(None)
    }
    fn list(&self, query: HistoryPageQuery) -> Result<HistoryPage, HistoryError>;
    fn preview(&self, checkpoint: CheckpointId) -> Result<SnapshotPreview, HistoryError>;
    /// Lists checkpoint resources for a focused document comparison. Providers
    /// may implement this without reading every checkpoint blob; the default
    /// keeps existing History implementations compatible.
    fn preview_resource_paths(
        &self,
        checkpoint: CheckpointId,
    ) -> Result<SnapshotResourcePaths, HistoryError> {
        let preview = self.preview(checkpoint)?;
        Ok(SnapshotResourcePaths {
            checkpoint: preview.checkpoint,
            resource_paths: preview.resources.into_keys().collect(),
        })
    }
    fn read_resource(
        &self,
        checkpoint: CheckpointId,
        path: &CanonicalRelativePath,
    ) -> Result<CheckpointResource, HistoryError> {
        Err(HistoryError::UnknownResource {
            checkpoint,
            path: path.clone(),
        })
    }
    fn restore(&self, checkpoint: CheckpointId) -> Result<RestorePlan, HistoryError>;
    fn verify(&self) -> Result<HistoryIntegrityReport, HistoryError>;
    fn maintain(&self, budget: MaintenanceBudget) -> Result<MaintenanceReport, HistoryError>;
}

#[cfg(test)]
mod history_store_contract_tests;
