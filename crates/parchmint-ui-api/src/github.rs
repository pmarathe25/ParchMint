//! GitHub account values and session-scoped project sync operations.

use parchmint_history_api::CheckpointId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GitHubRepositoryId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepository {
    pub id: GitHubRepositoryId,
    pub full_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubRepositoryList {
    SignInRequired,
    Repositories(Vec<GitHubRepository>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubDeviceAuthorization {
    pub user_code: String,
    pub verification_uri: String,
    /// Opaque handle to the pending authorization held by the desktop.
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubDraft {
    pub checkpoint: CheckpointId,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GitHubSyncStatus {
    #[default]
    Disconnected,
    SavedOnDevice,
    Syncing,
    Synced,
    IncomingChanges,
    AutomaticMergeReady,
    RecoveryRequired(String),
    Paused(String),
    ReviewRequired {
        both_drafts_backed_up: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubChoice {
    Local,
    Published,
    /// One plain-text paragraph per line, for an eligible chapter conflict.
    EditedChapter(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubReviewItem {
    pub key: String,
    pub title: String,
    pub base: String,
    pub local: String,
    pub published: String,
    pub choice: Option<GitHubChoice>,
    /// Complete rendered chapter inputs, ordered by base, local, published.
    pub chapter_versions: Option<[Vec<GitHubChapterPreview>; 3]>,
    /// Draft text for a chapter that can be edited without losing notes or formatting.
    pub editable_chapter: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubChapterPreview {
    pub title: String,
    pub html: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubReview {
    pub id: String,
    pub both_drafts_backed_up: bool,
    pub local_label: String,
    pub published_label: String,
    pub items: Vec<GitHubReviewItem>,
}

/// Network and persistence operations run on background workers.
/// Review and choice operations must validate the exact review identity.
pub trait ProjectGitHubSyncPort: Send + Sync {
    fn status(&self) -> GitHubSyncStatus;
    /// Cached repository metadata. Older bindings may have only an ID until
    /// their next successful verification.
    fn connected_repository(&self) -> Option<GitHubRepository> {
        None
    }
    fn adopted_generation(&self) -> u64 {
        0
    }
    /// Wake the session's background sync probe after opening or resuming.
    fn request_background_sync(&self) {}
    /// Drive a deterministic probe from the interaction harness.
    #[doc(hidden)]
    fn probe_for_tests(&self) {}
    fn connect(&self, repository: GitHubRepositoryId) -> Result<(), String>;
    fn sync(&self) -> Result<(), String>;
    /// Installs an already fetched checkpoint without contacting GitHub.
    fn apply_prepared(&self) -> Result<(), String>;
    fn disconnect(&self) -> Result<(), String>;
    fn review(&self) -> Result<Option<GitHubReview>, String>;
    fn choose(&self, review_id: String, key: String, choice: GitHubChoice) -> Result<(), String>;
    fn apply_review(&self, review_id: String) -> Result<(), String>;
}
