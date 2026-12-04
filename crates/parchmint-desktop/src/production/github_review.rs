//! Local review state. The pinned History checkpoints supply the review inputs.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader},
    path::Path,
};

use parchmint_domain::encode_stable_id;
use parchmint_history_api::{CheckpointId, CheckpointOriginals};
use parchmint_project_format::{MergeConflict, MergeSelection, ProjectMergePlan};
use parchmint_ui_api::{GitHubChapterPreview, GitHubChoice, GitHubReview, GitHubReviewItem};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const REVIEW_VERSION: u32 = 1;

#[derive(Clone)]
pub(super) struct ReviewFile {
    pub repo_id: u64,
    pub base: CheckpointId,
    pub originals: CheckpointOriginals,
    pub both_backed_up: bool,
    choices: BTreeMap<String, SavedChoice>,
}

#[derive(Deserialize, Serialize)]
struct ReviewRecord {
    version: u32,
    repo_id: u64,
    base: [u8; 16],
    published: [u8; 16],
    draft: [u8; 16],
    both_backed_up: bool,
    choices: BTreeMap<String, SavedChoice>,
}

#[derive(Clone, Deserialize, Serialize)]
struct SavedChoice {
    fingerprint: [u8; 32],
    choice: SavedDecision,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SavedDecision {
    Local,
    Published,
    EditedChapter(String),
}

impl ReviewFile {
    pub(super) fn new(repo_id: u64, base: CheckpointId, originals: CheckpointOriginals) -> Self {
        Self {
            repo_id,
            base,
            originals,
            both_backed_up: false,
            choices: BTreeMap::new(),
        }
    }

    pub(super) fn read(path: &Path) -> Result<Option<Self>, String> {
        let Some(record) = read_json::<ReviewRecord>(path)? else {
            return Ok(None);
        };
        if record.version != REVIEW_VERSION {
            return Err("This GitHub review was saved in an unsupported format.".into());
        }
        Ok(Some(Self {
            repo_id: record.repo_id,
            base: CheckpointId::from_bytes(record.base),
            originals: CheckpointOriginals {
                published: CheckpointId::from_bytes(record.published),
                draft: CheckpointId::from_bytes(record.draft),
            },
            both_backed_up: record.both_backed_up,
            choices: record.choices,
        }))
    }

    pub(super) fn save(&self, path: &Path) -> Result<(), String> {
        write_json(
            path,
            &ReviewRecord {
                version: REVIEW_VERSION,
                repo_id: self.repo_id,
                base: *self.base.as_bytes(),
                published: *self.originals.published.as_bytes(),
                draft: *self.originals.draft.as_bytes(),
                both_backed_up: self.both_backed_up,
                choices: self.choices.clone(),
            },
        )
    }

    pub(super) fn id(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.repo_id,
            encode_stable_id(self.base.as_bytes()),
            encode_stable_id(self.originals.published.as_bytes()),
            encode_stable_id(self.originals.draft.as_bytes()),
        )
    }

    pub(super) fn view(&self, plan: &ProjectMergePlan) -> GitHubReview {
        GitHubReview {
            id: self.id(),
            both_drafts_backed_up: self.both_backed_up,
            local_label: checkpoint_label("Draft", self.originals.draft),
            published_label: checkpoint_label("GitHub", self.originals.published),
            items: plan
                .conflicts()
                .iter()
                .map(|conflict| GitHubReviewItem {
                    key: conflict.key.clone(),
                    title: conflict.label.clone(),
                    base: conflict.base.clone(),
                    local: conflict.local.clone(),
                    published: conflict.remote.clone(),
                    choice: self.choice_for(conflict).map(|saved| match &saved.choice {
                        SavedDecision::Local => GitHubChoice::Local,
                        SavedDecision::Published => GitHubChoice::Published,
                        SavedDecision::EditedChapter(text) => {
                            GitHubChoice::EditedChapter(text.clone())
                        }
                    }),
                    chapter_versions: conflict.chapter_versions.as_ref().map(|versions| {
                        std::array::from_fn(|index| {
                            versions[index]
                                .iter()
                                .map(|chapter| GitHubChapterPreview {
                                    title: chapter.title.clone(),
                                    html: chapter.html.clone(),
                                    notes: chapter.notes.clone(),
                                })
                                .collect()
                        })
                    }),
                    editable_chapter: conflict.editable_plain_chapter().map(str::to_owned),
                })
                .collect(),
        }
    }

    pub(super) fn selections(&self, plan: &ProjectMergePlan) -> BTreeMap<String, MergeSelection> {
        plan.conflicts()
            .iter()
            .filter_map(|conflict| {
                let choice = match &self.choice_for(conflict)?.choice {
                    SavedDecision::Local => MergeSelection::Local,
                    SavedDecision::Published => MergeSelection::Remote,
                    SavedDecision::EditedChapter(text) => conflict.edit_plain_chapter(text).ok()?,
                };
                Some((conflict.key.clone(), choice))
            })
            .collect()
    }

    pub(super) fn choose(
        &mut self,
        plan: &ProjectMergePlan,
        key: &str,
        choice: GitHubChoice,
    ) -> Result<(), String> {
        let conflict = plan
            .conflicts()
            .iter()
            .find(|conflict| conflict.key == key)
            .ok_or_else(|| "This change is no longer in the GitHub review.".to_owned())?;
        let choice = match choice {
            GitHubChoice::Local => SavedDecision::Local,
            GitHubChoice::Published => SavedDecision::Published,
            GitHubChoice::EditedChapter(text) => {
                conflict
                    .edit_plain_chapter(&text)
                    .map_err(|error| error.to_string())?;
                SavedDecision::EditedChapter(text)
            }
        };
        self.choices.insert(
            key.to_owned(),
            SavedChoice {
                fingerprint: *conflict.input_fingerprint.as_bytes(),
                choice,
            },
        );
        Ok(())
    }

    pub(super) fn carry_choices_from(&mut self, previous: &Self) {
        if self.repo_id == previous.repo_id {
            self.choices.clone_from(&previous.choices);
        }
    }

    fn choice_for(&self, conflict: &MergeConflict) -> Option<&SavedChoice> {
        self.choices
            .get(&conflict.key)
            .filter(|saved| &saved.fingerprint == conflict.input_fingerprint.as_bytes())
    }
}

pub(super) fn checkpoint_label(origin: &str, checkpoint: CheckpointId) -> String {
    let id = encode_stable_id(checkpoint.as_bytes());
    format!("{origin} · Checkpoint {}", &id[..8])
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Could not open the local GitHub sync record.".into()),
    };
    serde_json::from_reader(BufReader::new(file))
        .map(Some)
        .map_err(|_| "Could not read the local GitHub sync record.".into())
}

pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let failure = || "Could not durably save the local GitHub sync record.".to_owned();
    let parent = path.parent().ok_or_else(failure)?;
    #[cfg(unix)]
    let existing_ancestor = {
        let mut ancestor = parent;
        while !ancestor.try_exists().map_err(|_| failure())? {
            ancestor = ancestor.parent().ok_or_else(failure)?;
        }
        ancestor
    };
    fs::create_dir_all(parent).map_err(|_| failure())?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| failure())?;
    serde_json::to_writer(temporary.as_file_mut(), value).map_err(|_| failure())?;
    temporary.as_file().sync_all().map_err(|_| failure())?;
    // Close the writer before the rename. An open handle on a newly
    // published record can prevent a second Windows writer from replacing it.
    let mut staged = temporary.into_temp_path();
    for attempt in 0.. {
        match staged.persist(path) {
            Ok(()) => break,
            Err(error)
                if cfg!(windows)
                    && attempt < 5
                    && matches!(error.error.raw_os_error(), Some(5 | 32 | 33)) =>
            {
                staged = error.path;
                std::thread::sleep(std::time::Duration::from_millis(5 << attempt));
            }
            Err(error) => return Err(format!("{} {}", failure(), error.error)),
        }
    }
    #[cfg(unix)]
    for directory in parent.ancestors() {
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| failure())?;
        if directory == existing_ancestor {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parchmint_domain::{DocumentId, NodeId, Project, ProjectId};
    use parchmint_project_format::{CanonicalInputSet, ProjectFormatCodec};
    use serde::ser::{Error as _, SerializeSeq};

    fn review_file(published: u8) -> ReviewFile {
        ReviewFile::new(
            123,
            CheckpointId::from_bytes([1; 16]),
            CheckpointOriginals {
                published: CheckpointId::from_bytes([published; 16]),
                draft: CheckpointId::from_bytes([3; 16]),
            },
        )
    }

    fn chapter_plan(published: &str, title: &str) -> ProjectMergePlan {
        let codec = ProjectFormatCodec::default();
        let document = DocumentId::from_bytes([4; 16]);
        let mut project = Project::new(ProjectId::from_bytes([5; 16]));
        project
            .nodes
            .try_insert_document(
                NodeId::from_bytes([6; 16]),
                document,
                NodeId::manuscript_root(),
                0,
                "Chapter",
            )
            .unwrap();
        let encode = |project: &Project, html: &str| {
            let mut input = CanonicalInputSet::default();
            let encoding = codec
                .encode_domain_project(
                    project,
                    &BTreeMap::from([(document, html.into())]),
                    &BTreeMap::new(),
                    &Default::default(),
                )
                .unwrap();
            for (path, resource) in encoding.resources {
                if path.as_str() == ".parchmint/format-version" {
                    input.format_control = Some(resource.bytes);
                } else {
                    input.resources.insert(path, resource.bytes);
                }
            }
            input
        };
        let mut remote = project.clone();
        remote.display_title = title.into();
        codec
            .plan_merge(
                encode(&project, "<p>Base text</p>"),
                encode(&project, "<p>Local text</p>"),
                encode(&remote, published),
            )
            .unwrap()
    }

    #[test]
    fn edited_review_reopens_and_only_carries_exact_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sync").join("review.json");
        assert!(ReviewFile::read(&path).unwrap().is_none());
        let plan = chapter_plan("<p>Published text</p>", "Published project");
        let key = &plan.conflicts()[0].key;
        let choice = GitHubChoice::EditedChapter("Merged <excerpt>\r\nNext paragraph".into());
        let id = {
            let mut review = review_file(2);
            assert!(
                review
                    .choose(&plan, "unknown conflict", choice.clone())
                    .is_err()
            );
            review.choose(&plan, key, choice.clone()).unwrap();
            review.both_backed_up = true;
            review.save(&path).unwrap();
            review.id()
        };

        let reopened = ReviewFile::read(&path).unwrap().unwrap();
        assert_eq!(reopened.id(), id);
        assert!(reopened.both_backed_up);
        let view = reopened.view(&plan);
        assert_eq!(
            view.items[0].editable_chapter.as_deref(),
            Some("Local text")
        );
        assert_eq!(view.items[0].choice, Some(choice.clone()));
        let resolution = plan.resolve(&reopened.selections(&plan)).unwrap();
        assert!(
            resolution.resources.values().any(|value| {
                value.bytes == b"<p>Merged &lt;excerpt&gt;</p><p>Next paragraph</p>"
            })
        );

        let mut advanced = review_file(7);
        advanced.carry_choices_from(&reopened);
        let same_conflict = chapter_plan("<p>Published text</p>", "New project title");
        assert_ne!(advanced.id(), id);
        assert!(!advanced.both_backed_up);
        assert_eq!(advanced.view(&same_conflict).items[0].choice, Some(choice));

        let changed_conflict = chapter_plan("<p>New published text</p>", "New project title");
        assert!(advanced.selections(&changed_conflict).is_empty());
        assert_eq!(advanced.view(&changed_conflict).items[0].choice, None);
        advanced.repo_id += 1;
        let mut different_repository = review_file(2);
        different_repository.carry_choices_from(&advanced);
        assert!(different_repository.selections(&plan).is_empty());
    }

    #[test]
    fn failed_serialization_leaves_the_previous_record_readable() {
        struct Interrupted;

        impl Serialize for Interrupted {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut sequence = serializer.serialize_seq(Some(2))?;
                sequence.serialize_element("part of an incomplete write")?;
                Err(S::Error::custom("interrupted"))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("record.json");
        write_json(&path, &vec![2, 3]).unwrap();
        assert!(write_json(&path, &Interrupted).is_err());
        assert_eq!(read_json::<Vec<i32>>(&path).unwrap(), Some(vec![2, 3]));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn racing_publications_leave_one_complete_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("record.json");
        let first = "a".repeat(16 * 1024);
        let second = "b".repeat(16 * 1024);
        let ready = std::sync::Barrier::new(2);
        let publish = |value: &String| {
            ready.wait();
            write_json(&path, value).unwrap();
        };
        for _ in 0..16 {
            std::thread::scope(|scope| {
                scope.spawn(|| publish(&first));
                scope.spawn(|| publish(&second));
            });
            let stored = read_json::<String>(&path).unwrap().unwrap();
            assert!(stored == first || stored == second);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
