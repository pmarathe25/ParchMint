use std::fmt::Debug;

use parchmint_domain::{MetadataCatalog, OrderedTree};

use super::*;

/// A stable resource-and-field identity within a three-way comparison.
pub type MergeConflictKey = String;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeChapterPreview {
    pub title: String,
    pub html: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    pub key: MergeConflictKey,
    pub label: String,
    pub base: String,
    pub local: String,
    pub remote: String,
    /// Canonical chapter previews, grouped by base, local, and remote.
    pub chapter_versions: Option<[Vec<MergeChapterPreview>; 3]>,
    /// Fingerprint of the exact three values. Persisted choices must match it.
    pub input_fingerprint: ContentHash,
    pub allows_edited_chapter: bool,
    editable_plain_chapter: Option<String>,
}

impl MergeConflict {
    /// Draft text for a chapter whose three versions contain only plain paragraphs.
    pub fn editable_plain_chapter(&self) -> Option<&str> {
        self.editable_plain_chapter.as_deref()
    }

    /// Build a plain-paragraph resolution without discarding marks or notes.
    pub fn edit_plain_chapter(&self, text: &str) -> Result<MergeSelection, FormatError> {
        if self.editable_plain_chapter.is_none() {
            return Err(FormatError::InvalidDocument(
                "chapter has formatting or notes that require a side choice".into(),
            ));
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if text
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
        {
            return Err(FormatError::InvalidDocument(
                "combined chapter contains an unsupported control character".into(),
            ));
        }
        let mut html = String::new();
        for paragraph in text.split('\n') {
            html.push_str("<p>");
            escape_html_text(paragraph, &mut html);
            html.push_str("</p>");
        }
        let body = ProjectFormatCodec::default().decode_document(html.as_bytes())?;
        Ok(MergeSelection::EditedChapter {
            html: body.as_html().to_owned(),
            annotations: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeSelection {
    Local,
    Remote,
    EditedChapter {
        html: String,
        annotations: Vec<AnnotationThread>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeError {
    MissingChoice(MergeConflictKey),
    InvalidChoice(MergeConflictKey),
    InvalidResult(FormatError),
}

impl fmt::Display for MergeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingChoice(key) => write!(formatter, "missing merge choice for {key}"),
            Self::InvalidChoice(key) => write!(formatter, "invalid merge choice for {key}"),
            Self::InvalidResult(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl Error for MergeError {}

/// In-memory comparison of three immutable canonical checkpoints.
pub struct ProjectMergePlan {
    base: Snapshot,
    local: Snapshot,
    remote: Snapshot,
    conflicts: Vec<MergeConflict>,
    whole_project_conflict: bool,
    fallback_fingerprint: ContentHash,
}

impl ProjectFormatCodec {
    /// Compare validated structured checkpoints from the same project. The
    /// caller verifies checkpoint ancestry and project identity before planning.
    pub fn plan_merge(
        &self,
        base: CanonicalInputSet,
        local: CanonicalInputSet,
        remote: CanonicalInputSet,
    ) -> Result<ProjectMergePlan, FormatError> {
        let fallback_fingerprint = checkpoint_fingerprint([&base, &local, &remote]);
        let base = Snapshot::decode(self, base)?;
        let local = Snapshot::decode(self, local)?;
        let remote = Snapshot::decode(self, remote)?;
        let mut review = Review::default();
        let result = merge_snapshots(&base, &local, &remote, &mut review)
            .and_then(|snapshot| snapshot.encode(self));
        let whole_project_conflict = result.is_err();
        if whole_project_conflict {
            review.conflicts.clear();
            review.conflicts.insert(
                "project".into(),
                MergeConflict {
                    key: "project".into(),
                    label: "Incompatible project changes".into(),
                    base: base.project.display_title.clone(),
                    local: describe_changes(&base, &local),
                    remote: describe_changes(&base, &remote),
                    chapter_versions: None,
                    input_fingerprint: fallback_fingerprint,
                    allows_edited_chapter: false,
                    editable_plain_chapter: None,
                },
            );
        }
        Ok(ProjectMergePlan {
            base,
            local,
            remote,
            conflicts: review.conflicts.into_values().collect(),
            whole_project_conflict,
            fallback_fingerprint,
        })
    }
}

impl ProjectMergePlan {
    pub fn conflicts(&self) -> &[MergeConflict] {
        &self.conflicts
    }

    /// Resolve only the reviewed inputs. The resulting encoding is validated
    /// again before it can be passed to the save transaction.
    pub fn resolve(
        &self,
        choices: &BTreeMap<MergeConflictKey, MergeSelection>,
    ) -> Result<CanonicalProjectEncoding, MergeError> {
        for key in choices.keys() {
            if !self.conflicts.iter().any(|conflict| &conflict.key == key) {
                return Err(MergeError::InvalidChoice(key.clone()));
            }
        }
        for conflict in &self.conflicts {
            match choices.get(&conflict.key) {
                None => return Err(MergeError::MissingChoice(conflict.key.clone())),
                Some(MergeSelection::EditedChapter { .. }) if !conflict.allows_edited_chapter => {
                    return Err(MergeError::InvalidChoice(conflict.key.clone()));
                }
                Some(_) => {}
            }
        }
        let codec = ProjectFormatCodec::default();
        if self.whole_project_conflict {
            return match choices.get("project") {
                Some(MergeSelection::Local) => &self.local,
                Some(MergeSelection::Remote) => &self.remote,
                _ => return Err(MergeError::InvalidChoice("project".into())),
            }
            .encode(&codec)
            .map_err(MergeError::InvalidResult);
        }
        let mut review = Review {
            choices: Some(choices),
            conflicts: BTreeMap::new(),
        };
        let result = merge_snapshots(&self.base, &self.local, &self.remote, &mut review);
        for (key, conflict) in &review.conflicts {
            if !self.conflicts.iter().any(|original| {
                original.key == *key && original.input_fingerprint == conflict.input_fingerprint
            }) {
                return Err(MergeError::InvalidChoice(key.clone()));
            }
        }
        result
            .and_then(|snapshot| snapshot.encode(&codec))
            .map_err(MergeError::InvalidResult)
    }

    /// Identifies the checkpoint triple even for fully automatic merges.
    pub fn input_fingerprint(&self) -> ContentHash {
        self.fallback_fingerprint
    }
}

fn checkpoint_fingerprint(inputs: [&CanonicalInputSet; 3]) -> ContentHash {
    let mut hash = Sha256::new();
    for input in inputs {
        hash.update(
            ContentHash::of_bytes(input.format_control.as_deref().unwrap_or_default()).as_bytes(),
        );
        hash.update((input.resources.len() as u64).to_le_bytes());
        for (path, bytes) in &input.resources {
            hash.update(ContentHash::of_bytes(path.as_str().as_bytes()).as_bytes());
            hash.update(ContentHash::of_bytes(bytes).as_bytes());
        }
    }
    ContentHash(hash.finalize().into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chapter {
    body: CanonicalDocument,
    annotations: Option<Vec<AnnotationThread>>,
}

#[derive(Debug, Clone)]
struct Snapshot {
    project: Project,
    chapters: BTreeMap<DomainDocumentId, Chapter>,
    originals: BTreeMap<CanonicalRelativePath, CanonicalResearchOriginal>,
    css: BTreeMap<String, CssRule>,
}

impl Snapshot {
    fn decode(codec: &ProjectFormatCodec, input: CanonicalInputSet) -> Result<Self, FormatError> {
        let mut resources = codec.decode_project(input)?.resources;
        let project_path = CanonicalRelativePath::parse("project.toml")?;
        let Some(CanonicalResource::Manifest(manifest)) = resources.remove(&project_path) else {
            return Err(FormatError::MissingManifest);
        };
        let css_path = CanonicalRelativePath::parse("styles.css")?;
        let styles = match resources.remove(&css_path) {
            Some(CanonicalResource::Styles(styles)) => Some(styles),
            _ => None,
        };
        let (mut project, paths) = codec
            .decode_domain_project_with_styles(&manifest, styles.as_ref(), ProjectId::default())?
            .ok_or_else(|| invalid("merge requires the structured project format"))?;
        let dictionary_path = CanonicalRelativePath::parse("dictionary.txt")?;
        if let Some(CanonicalResource::Dictionary(dictionary)) = resources.remove(&dictionary_path)
        {
            for word in dictionary.entries() {
                project.dictionary.insert(word).map_err(domain_error)?;
            }
        }
        let mut chapters = BTreeMap::new();
        for (id, path) in paths.documents {
            let Some(CanonicalResource::Document(body)) = resources.remove(&path) else {
                return Err(FormatError::InvalidDocument(format!(
                    "missing body for {path}"
                )));
            };
            let annotation_path = annotation_path(&stable_id_text(id.as_bytes()))?;
            let annotations = match resources.remove(&annotation_path) {
                Some(CanonicalResource::Annotations(annotations)) => {
                    let threads = annotations.typed_threads()?;
                    validate_annotation_ranges(&body, &threads)?;
                    Some(threads)
                }
                _ => None,
            };
            chapters.insert(id, Chapter { body, annotations });
        }
        let mut originals = BTreeMap::new();
        for path in paths.research_originals.into_values() {
            let Some(CanonicalResource::ResearchOriginal(original)) = resources.remove(&path)
            else {
                return Err(invalid("missing declared research original"));
            };
            originals.insert(path, original);
        }
        if let Some(path) = resources.keys().next() {
            return Err(FormatError::UnsupportedResource {
                path: path.to_string(),
            });
        }
        let css = styles
            .into_iter()
            .flat_map(|styles| styles.rules)
            .filter(|rule| managed_style_id(&rule.selector).is_none())
            .map(|rule| (rule.selector.clone(), rule))
            .collect();
        Ok(Self {
            project,
            chapters,
            originals,
            css,
        })
    }

    fn encode(&self, codec: &ProjectFormatCodec) -> Result<CanonicalProjectEncoding, FormatError> {
        let mut existing = self
            .originals
            .iter()
            .map(|(path, original)| (path.clone(), original.bytes().to_vec()))
            .collect::<BTreeMap<_, _>>();
        if !self.css.is_empty() {
            let styles = CanonicalStyles {
                rules: self.css.values().cloned().collect(),
            };
            existing.insert(
                CanonicalRelativePath::parse("styles.css")?,
                styles.as_css().into_bytes(),
            );
        }
        let mut bodies = BTreeMap::new();
        let mut annotations = BTreeMap::new();
        for (id, chapter) in &self.chapters {
            bodies.insert(*id, chapter.body.as_html().to_string());
            if let Some(threads) = &chapter.annotations {
                annotations.insert(*id, threads.clone());
            }
        }
        let encoding = codec.encode_domain_project_with_annotations(
            &self.project,
            &bodies,
            &annotations,
            &existing,
            &CanonicalProjectPathMap::default(),
            &CanonicalPersistenceFrontier::default(),
        )?;
        let control = CanonicalRelativePath::parse(".parchmint/format-version")?;
        Self::decode(
            codec,
            CanonicalInputSet {
                format_control: encoding
                    .resources
                    .get(&control)
                    .map(|bytes| bytes.bytes.clone()),
                resources: encoding
                    .resources
                    .iter()
                    .filter(|(path, _)| **path != control)
                    .map(|(path, bytes)| (path.clone(), bytes.bytes.clone()))
                    .collect(),
            },
        )?;
        Ok(encoding)
    }
}

fn invalid(reason: &str) -> FormatError {
    FormatError::InvalidManifest(reason.into())
}

fn domain_error(error: parchmint_domain::DomainError) -> FormatError {
    FormatError::InvalidManifest(error.to_string())
}

#[derive(Default)]
struct Review<'a> {
    choices: Option<&'a BTreeMap<MergeConflictKey, MergeSelection>>,
    conflicts: BTreeMap<MergeConflictKey, MergeConflict>,
}

impl<'a> Review<'a> {
    fn choose(
        &mut self,
        key: String,
        label: &str,
        previews: [String; 3],
        allow_edit: bool,
    ) -> Option<&'a MergeSelection> {
        let fingerprint = ContentHash::of_bytes(format!("{previews:?}").as_bytes());
        self.insert_conflict(key, label, previews, allow_edit, fingerprint)
    }

    fn choose_with_inputs(
        &mut self,
        key: String,
        label: &str,
        previews: [String; 3],
        allow_edit: bool,
        exact_inputs: &impl Debug,
    ) -> Option<&'a MergeSelection> {
        let fingerprint = ContentHash::of_bytes(format!("{exact_inputs:?}").as_bytes());
        self.insert_conflict(key, label, previews, allow_edit, fingerprint)
    }

    fn insert_conflict(
        &mut self,
        key: String,
        label: &str,
        previews: [String; 3],
        allow_edit: bool,
        input_fingerprint: ContentHash,
    ) -> Option<&'a MergeSelection> {
        let [base, local, remote] = previews;
        self.conflicts.insert(
            key.clone(),
            MergeConflict {
                key: key.clone(),
                label: label.into(),
                base,
                local,
                remote,
                chapter_versions: None,
                input_fingerprint,
                allows_edited_chapter: allow_edit,
                editable_plain_chapter: None,
            },
        );
        self.choices.and_then(|choices| choices.get(&key))
    }

    fn chapter_versions(&mut self, key: &str, versions: [Vec<MergeChapterPreview>; 3]) {
        if let Some(conflict) = self.conflicts.get_mut(key) {
            conflict.chapter_versions = Some(versions);
        }
    }

    fn value<T: Clone + PartialEq + Debug>(
        &mut self,
        key: String,
        label: &str,
        base: &T,
        local: &T,
        remote: &T,
    ) -> T {
        if let Some(value) = three_way(base, local, remote) {
            return value.clone();
        }
        match self.choose(
            key,
            label,
            [base, local, remote].map(|value| format!("{value:?}")),
            false,
        ) {
            Some(MergeSelection::Remote) => remote.clone(),
            _ => local.clone(),
        }
    }
}

fn three_way<'a, T: PartialEq + ?Sized>(base: &'a T, local: &'a T, remote: &'a T) -> Option<&'a T> {
    if local == remote || remote == base {
        Some(local)
    } else if local == base {
        Some(remote)
    } else {
        None
    }
}

fn map_keys<K: Copy + Ord, V>(maps: [&BTreeMap<K, V>; 3]) -> BTreeSet<K> {
    maps.into_iter()
        .flat_map(|map| map.keys().copied())
        .collect()
}

fn merge_map<K: Copy + Ord, V: Clone + PartialEq + Debug>(
    review: &mut Review<'_>,
    maps: [&BTreeMap<K, V>; 3],
    key: impl Fn(K) -> String,
    label: &str,
) -> BTreeMap<K, V> {
    let [base, local, remote] = maps;
    map_keys(maps)
        .into_iter()
        .filter_map(|id| {
            review
                .value(
                    key(id),
                    label,
                    &base.get(&id),
                    &local.get(&id),
                    &remote.get(&id),
                )
                .cloned()
                .map(|value| (id, value))
        })
        .collect()
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct NodeEntry {
    node: ProjectNode,
    parent: NodeId,
}

struct MergedOutline {
    tree: OrderedTree<NodeId, ProjectNode>,
    chapters: BTreeMap<DomainDocumentId, Chapter>,
    forced_nodes: BTreeMap<NodeId, usize>,
    forced_documents: BTreeMap<DomainDocumentId, usize>,
}

fn node_entries(project: &Project) -> BTreeMap<NodeId, NodeEntry> {
    project
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            project.nodes.parent(*id).map(|parent| {
                (
                    *id,
                    NodeEntry {
                        node: node.clone(),
                        parent,
                    },
                )
            })
        })
        .collect()
}

fn merge_nodes(
    base: &Snapshot,
    local: &Snapshot,
    remote: &Snapshot,
    review: &mut Review<'_>,
) -> Result<MergedOutline, FormatError> {
    let projects = [&base.project, &local.project, &remote.project];
    let maps = projects.map(node_entries);
    let mut forced = BTreeMap::new();
    let mut forced_documents = BTreeMap::new();
    let mut missing = maps[0]
        .keys()
        .copied()
        .filter(|id| maps[1].contains_key(id) != maps[2].contains_key(id))
        .collect::<Vec<_>>();
    missing.sort_by_key(|id| {
        let mut depth = 0;
        let mut parent = base.project.nodes.parent(*id);
        while let Some(id) = parent {
            depth += 1;
            parent = base.project.nodes.parent(id);
        }
        depth
    });
    for id in missing {
        if forced.contains_key(&id) {
            continue;
        }
        let mut scope = subtree(&base.project, id);
        for side in [local, remote] {
            scope.extend(subtree(&side.project, id));
        }
        let survivor = if maps[1].contains_key(&id) {
            local
        } else {
            remote
        };
        if !subtree_changed(base, survivor, &scope) {
            continue;
        }
        let previews = [base, local, remote].map(|side| {
            if !side.project.nodes.contains(id) {
                return "Deleted".into();
            }
            scope
                .iter()
                .filter_map(|id| {
                    let node = side.project.nodes.get(*id)?;
                    let chapter = chapter_for(side, node);
                    Some(format!(
                        "{}\n{}",
                        node.title,
                        chapter.map(chapter_preview).unwrap_or_default()
                    ))
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        });
        let exact_inputs = [base, local, remote].map(|side| {
            scope
                .iter()
                .map(|id| {
                    let node = side.project.nodes.get(*id);
                    (
                        node,
                        side.project.nodes.parent(*id),
                        side.project.nodes.children(*id),
                        node.and_then(|node| chapter_for(side, node)),
                        node.map(|node| originals_for(side, node)),
                        side.project.deleted.get(id),
                    )
                })
                .collect::<Vec<_>>()
        });
        let key = format!("node/{}/deletion", stable_id_text(id.as_bytes()));
        let selection = review.choose_with_inputs(
            key.clone(),
            "Deletion and edits",
            previews,
            false,
            &exact_inputs,
        );
        review.chapter_versions(
            &key,
            [base, local, remote].map(|side| {
                if !side.project.nodes.contains(id) {
                    return Vec::new();
                }
                scope
                    .iter()
                    .filter_map(|id| {
                        let node = side.project.nodes.get(*id)?;
                        chapter_for(side, node)
                            .map(|chapter| rendered_chapter(&node.title, chapter))
                    })
                    .collect()
            }),
        );
        let chosen = if matches!(selection, Some(MergeSelection::Remote)) {
            2
        } else {
            1
        };
        for id in scope {
            forced.entry(id).or_insert(chosen);
            for nodes in &maps {
                if let Some(entry) = nodes.get(&id)
                    && let NodeKind::Document(document) = entry.node.kind
                {
                    forced_documents.entry(document).or_insert(chosen);
                }
            }
        }
    }

    let mut nodes = BTreeMap::new();
    let mut chapters = BTreeMap::new();
    let snapshots = [base, local, remote];
    for id in map_keys([&maps[0], &maps[1], &maps[2]]) {
        let [b, l, r] = maps.each_ref().map(|nodes| nodes.get(&id));
        let key = format!("node/{}", stable_id_text(id.as_bytes()));
        let entry = if let Some(side) = forced.get(&id) {
            maps[*side].get(&id).cloned()
        } else if let (Some(b), Some(l), Some(r)) = (b, l, r)
            && b.node.kind == l.node.kind
            && l.node.kind == r.node.kind
        {
            let title = review.value(
                format!("{key}/title"),
                "Title",
                &b.node.title,
                &l.node.title,
                &r.node.title,
            );
            let synopsis = review.value(
                format!("{key}/synopsis"),
                "Synopsis",
                &b.node.synopsis,
                &l.node.synopsis,
                &r.node.synopsis,
            );
            let parent = review.value(
                format!("{key}/parent"),
                "Outline placement",
                &b.parent,
                &l.parent,
                &r.parent,
            );
            let metadata = merge_map(
                review,
                [&b.node.metadata, &l.node.metadata, &r.node.metadata],
                |field| format!("{key}/metadata/{}", stable_id_text(field.as_bytes())),
                "Metadata value",
            );
            let export_settings = merge_export(
                review,
                &key,
                [
                    &b.node.export_settings,
                    &l.node.export_settings,
                    &r.node.export_settings,
                ],
            );
            Some(NodeEntry {
                node: ProjectNode {
                    id,
                    kind: b.node.kind,
                    title,
                    synopsis,
                    metadata,
                    export_settings,
                },
                parent,
            })
        } else {
            review.value(key, "Outline item", &b, &l, &r).cloned()
        };
        if let Some(entry) = entry {
            if let NodeKind::Document(document) = entry.node.kind {
                let chapter = if let Some(side) = forced.get(&id) {
                    snapshots[*side].chapters.get(&document).cloned()
                } else {
                    merge_chapter(
                        review,
                        document,
                        &entry.node.title,
                        snapshots.map(|snapshot| snapshot.chapters.get(&document)),
                    )?
                };
                let chapter = chapter.ok_or_else(|| invalid("merged document body is missing"))?;
                if chapters.insert(document, chapter).is_some() {
                    return Err(invalid("merged document ID appears more than once"));
                }
            }
            nodes.insert(id, entry);
        }
    }

    let mut children = BTreeMap::<_, BTreeSet<_>>::new();
    for (id, entry) in &nodes {
        children.entry(entry.parent).or_default().insert(*id);
    }
    let mut tree = OrderedTree::new_project();
    let mut queue = ProjectSection::ALL.map(ProjectSection::root_id).to_vec();
    while let Some(parent) = queue.pop() {
        let Some(ids) = children.remove(&parent) else {
            continue;
        };
        let orders = projects.map(|project| project.nodes.children(parent).to_vec());
        let order = merge_order(
            review,
            &ids,
            orders,
            format!("node/{}/children", stable_id_text(parent.as_bytes())),
            "Sibling order",
        );
        for id in order {
            let entry = &nodes[&id];
            let index = tree.children(parent).len();
            match entry.node.kind {
                NodeKind::Group => tree.try_insert_group(id, parent, index, &entry.node.title),
                NodeKind::Document(document) => {
                    tree.try_insert_document(id, document, parent, index, &entry.node.title)
                }
                NodeKind::Root(_) => return Err(invalid("merged outline contains an extra root")),
            }
            .map_err(domain_error)?;
            *tree.get_mut(id).expect("inserted outline node") = entry.node.clone();
            queue.push(id);
        }
    }
    if !children.is_empty() {
        return Err(invalid("merged outline contains a cycle or missing parent"));
    }
    Ok(MergedOutline {
        tree,
        chapters,
        forced_nodes: forced,
        forced_documents,
    })
}

fn subtree(project: &Project, id: NodeId) -> BTreeSet<NodeId> {
    let mut entries = BTreeSet::new();
    let mut queue = vec![id];
    while let Some(id) = queue.pop() {
        if project.nodes.contains(id) && entries.insert(id) {
            queue.extend(project.nodes.children(id));
        }
    }
    entries
}

fn chapter_for<'a>(snapshot: &'a Snapshot, node: &ProjectNode) -> Option<&'a Chapter> {
    match node.kind {
        NodeKind::Document(id) => snapshot.chapters.get(&id),
        _ => None,
    }
}

fn describe_changes(base: &Snapshot, side: &Snapshot) -> String {
    let mut descriptions = vec![side.project.display_title.clone()];
    let before = &base.project.nodes;
    let after = &side.project.nodes;
    for (id, node) in after.iter().filter(|(id, _)| !id.is_fixed_root()) {
        match before.get(*id) {
            None => descriptions.push(format!("Added {}", node.title)),
            Some(previous) => {
                if previous != node || chapter_for(base, previous) != chapter_for(side, node) {
                    descriptions.push(format!("Edited {}", node.title));
                }
                if before.parent(*id) != after.parent(*id)
                    && let Some(parent) = after.parent(*id).and_then(|id| after.get(id))
                {
                    descriptions.push(format!("Moved {} into {}", node.title, parent.title));
                }
                if compare_existing_siblings(
                    *id,
                    before
                        .parent(*id)
                        .map_or(&[], |parent| before.children(parent)),
                    after
                        .parent(*id)
                        .map_or(&[], |parent| after.children(parent)),
                ) {
                    descriptions.push(format!("Changed placement of {}", node.title));
                }
            }
        }
    }
    descriptions.extend(
        before
            .iter()
            .filter(|(id, _)| !after.contains(**id))
            .map(|(_, node)| format!("Deleted {}", node.title)),
    );
    descriptions.join("\n")
}

fn originals_for<'a>(
    snapshot: &'a Snapshot,
    node: &ProjectNode,
) -> Vec<(&'a ResearchSourceId, &'a ResearchOriginal)> {
    let NodeKind::Document(document) = node.kind else {
        return Vec::new();
    };
    snapshot
        .project
        .research_originals
        .iter()
        .filter(|(_, metadata)| metadata.document == document)
        .collect()
}

fn subtree_changed(base: &Snapshot, side: &Snapshot, scope: &BTreeSet<NodeId>) -> bool {
    let b = &base.project.nodes;
    let s = &side.project.nodes;
    scope.iter().any(|id| {
        let (Some(before), Some(after)) = (b.get(*id), s.get(*id)) else {
            return b.contains(*id) != s.contains(*id);
        };
        if before != after
            || b.parent(*id) != s.parent(*id)
            || b.children(*id) != s.children(*id)
            || chapter_for(base, before) != chapter_for(side, after)
            || originals_for(base, before) != originals_for(side, after)
        {
            return true;
        }
        let Some(parent) = b.parent(*id) else {
            return false;
        };
        compare_existing_siblings(*id, b.children(parent), s.children(parent))
    })
}

fn compare_existing_siblings(id: NodeId, base: &[NodeId], side: &[NodeId]) -> bool {
    let before = |siblings: &[NodeId]| {
        siblings
            .iter()
            .take_while(|node| **node != id)
            .copied()
            .collect::<BTreeSet<_>>()
    };
    let before_base = before(base);
    let before_side = before(side);
    base.iter()
        .filter(|other| side.contains(other))
        .any(|other| before_base.contains(other) != before_side.contains(other))
}

fn merge_export(
    review: &mut Review<'_>,
    key: &str,
    [b, l, r]: [&ProjectExportSettings; 3],
) -> ProjectExportSettings {
    ProjectExportSettings {
        excluded: review.value(
            format!("{key}/export/excluded"),
            "Exclude from export",
            &b.excluded,
            &l.excluded,
            &r.excluded,
        ),
        emit_titles: review.value(
            format!("{key}/export/titles"),
            "Export titles",
            &b.emit_titles,
            &l.emit_titles,
            &r.emit_titles,
        ),
        starts_new_page: review.value(
            format!("{key}/export/new-page"),
            "Start a new page",
            &b.starts_new_page,
            &l.starts_new_page,
            &r.starts_new_page,
        ),
    }
}

fn merge_order<K: Copy + Ord + Debug>(
    review: &mut Review<'_>,
    ids: &BTreeSet<K>,
    orders: [Vec<K>; 3],
    key: String,
    label: &str,
) -> Vec<K> {
    let orders = orders.map(|mut order| {
        order.retain(|id| ids.contains(id));
        order
    });
    let finish = |order: &[K], other: &[K]| {
        let mut result = order.to_vec();
        let mut included = result.iter().copied().collect::<BTreeSet<_>>();
        for id in other.iter().chain(ids) {
            if included.insert(*id) {
                result.push(*id);
            }
        }
        result
    };
    let [base, local, remote] = &orders;
    if let Some(order) = three_way(base, local, remote)
        && order.len() == ids.len()
    {
        return order.clone();
    }
    // Reconcile relative positions. A unique topological order is required;
    // absence of a relation between independent additions may need review.
    if let Some(order) = combine_order(ids, &orders) {
        return order;
    }
    match review.choose(
        key,
        label,
        orders.each_ref().map(|order| format!("{order:?}")),
        false,
    ) {
        Some(MergeSelection::Remote) => finish(remote, local),
        _ => finish(local, remote),
    }
}

fn combine_order<K: Copy + Ord>(ids: &BTreeSet<K>, orders: &[Vec<K>; 3]) -> Option<Vec<K>> {
    // Bound pairwise work on huge simultaneous reorders.
    if ids.len() > 1_024 {
        return None;
    }
    let positions = orders.each_ref().map(|order| {
        order
            .iter()
            .enumerate()
            .map(|(index, id)| (*id, index))
            .collect::<BTreeMap<_, _>>()
    });
    let mut incoming = ids.iter().map(|id| (*id, 0)).collect::<BTreeMap<_, _>>();
    let mut edges = BTreeMap::<_, Vec<_>>::new();
    for (index, first) in ids.iter().enumerate() {
        for second in ids.iter().skip(index + 1) {
            let [b, l, r] = positions
                .each_ref()
                .map(|order| Some(order.get(first)? < order.get(second)?));
            let orientation = match (l, r) {
                (None, orientation) | (orientation, None) => orientation,
                (Some(l), Some(r)) if l == r => Some(l),
                (Some(l), Some(r)) => Some(*three_way(&b?, &l, &r)?),
            };
            if let Some(before) = orientation {
                let (from, to) = if before {
                    (*first, *second)
                } else {
                    (*second, *first)
                };
                edges.entry(from).or_default().push(to);
                *incoming.get_mut(&to)? += 1;
            }
        }
    }
    let mut ready = incoming
        .iter()
        .filter_map(|(id, count)| (*count == 0).then_some(*id))
        .collect::<BTreeSet<_>>();
    let mut result = Vec::with_capacity(ids.len());
    while ready.len() == 1 {
        let id = ready.pop_first()?;
        result.push(id);
        for successor in edges.remove(&id).unwrap_or_default() {
            let count = incoming.get_mut(&successor)?;
            *count -= 1;
            if *count == 0 {
                ready.insert(successor);
            }
        }
    }
    (result.len() == ids.len()).then_some(result)
}
fn merge_snapshots(
    base: &Snapshot,
    local: &Snapshot,
    remote: &Snapshot,
    review: &mut Review<'_>,
) -> Result<Snapshot, FormatError> {
    let [b, l, r] = [&base.project, &local.project, &remote.project];
    let mut project = Project::new(b.id);
    let outline = merge_nodes(base, local, remote, review)?;
    project.nodes = outline.tree;
    project.display_title = review.value(
        "project/title".into(),
        "Project title",
        &b.display_title,
        &l.display_title,
        &r.display_title,
    );
    project.author = review.value(
        "project/author".into(),
        "Author",
        &b.author,
        &l.author,
        &r.author,
    );
    project.export_settings = merge_export(
        review,
        "project",
        [&b.export_settings, &l.export_settings, &r.export_settings],
    );
    project.continuity_enabled =
        b.continuity_enabled || l.continuity_enabled || r.continuity_enabled;
    project.continuity_decisions = merge_map(
        review,
        [
            &b.continuity_decisions,
            &l.continuity_decisions,
            &r.continuity_decisions,
        ],
        |id| format!("continuity/{}", stable_id_text(id.as_bytes())),
        "Continuity decision",
    );
    project.deleted = merge_deletions(
        review,
        &project,
        [&b.deleted, &l.deleted, &r.deleted],
        &outline.forced_nodes,
    );
    project.styles = merge_styles(review, [b, l, r].map(|project| &project.styles))?;
    project.metadata = merge_metadata(review, [b, l, r].map(|project| &project.metadata))?;
    let words = [b, l, r].map(|project| project.dictionary.iter().collect::<BTreeSet<_>>());
    for word in words
        .iter()
        .flat_map(|set| set.iter().copied())
        .collect::<BTreeSet<_>>()
    {
        let [base, local, remote] = words.each_ref().map(|set| set.contains(word));
        if three_way(&base, &local, &remote).copied().unwrap_or(false) {
            project.dictionary.insert(word).map_err(domain_error)?;
        }
    }
    let originals = merge_originals(
        review,
        &mut project,
        [base, local, remote],
        &outline.forced_documents,
    )?;
    let css = merge_css(review, [base, local, remote].map(|snapshot| &snapshot.css));
    validate_node_metadata(&project, [b, l, r])?;
    Ok(Snapshot {
        project,
        chapters: outline.chapters,
        originals,
        css,
    })
}

fn merge_deletions(
    review: &mut Review<'_>,
    project: &Project,
    maps: [&BTreeMap<NodeId, DeletionTombstone>; 3],
    forced: &BTreeMap<NodeId, usize>,
) -> BTreeMap<NodeId, DeletionTombstone> {
    map_keys(maps)
        .into_iter()
        .filter_map(|id| {
            if project.nodes.contains(id) {
                return None;
            }
            let [base, local, remote] = maps.map(|map| map.get(&id));
            let selected = if let Some(side) = forced.get(&id) {
                maps[*side].get(&id)
            } else if let (None, Some(local), Some(remote)) = (base, local, remote)
                && local.subtree == remote.subtree
                && local.former_parent == remote.former_parent
            {
                // The same deletion can have different times and restore parents.
                Some(local)
            } else {
                review.value(
                    format!("deletion/{}", stable_id_text(id.as_bytes())),
                    "Recently deleted item",
                    &base,
                    &local,
                    &remote,
                )
            };
            selected.cloned().map(|value| (id, value))
        })
        .collect()
}

fn merge_metadata(
    review: &mut Review<'_>,
    catalogs: [&MetadataCatalog; 3],
) -> Result<MetadataCatalog, FormatError> {
    let maps = catalogs.map(|catalog| {
        catalog
            .iter()
            .map(|field| (field.id, field.clone()))
            .collect()
    });
    let merged = merge_map(
        review,
        maps.each_ref(),
        |id: parchmint_domain::MetadataFieldId| format!("field/{}", stable_id_text(id.as_bytes())),
        "Metadata field",
    );
    let ids = merged.keys().copied().collect();
    let order = merge_order(
        review,
        &ids,
        catalogs.map(|catalog| catalog.iter().map(|field| field.id).collect()),
        "field-order".into(),
        "Metadata field order",
    );
    let mut catalog = MetadataCatalog::default();
    for id in order {
        catalog.upsert(merged[&id].clone()).map_err(domain_error)?;
    }
    Ok(catalog)
}

fn merge_styles(
    review: &mut Review<'_>,
    catalogs: [&StyleCatalog; 3],
) -> Result<StyleCatalog, FormatError> {
    let maps = catalogs.map(|catalog| {
        catalog
            .iter()
            .map(|style| (style.id, style.clone()))
            .collect()
    });
    let merged = merge_map(
        review,
        maps.each_ref(),
        |id: StyleId| format!("style/{}", stable_id_text(id.as_bytes())),
        "Paragraph style",
    );
    let ids = merged.keys().copied().collect();
    let order = merge_order(
        review,
        &ids,
        catalogs.map(|catalog| catalog.iter().map(|style| style.id).collect()),
        "style-order".into(),
        "Paragraph style order",
    );
    StyleCatalog::from_definitions(order.into_iter().map(|id| merged[&id].clone()))
        .map_err(domain_error)
}

fn merge_css(
    review: &mut Review<'_>,
    maps: [&BTreeMap<String, CssRule>; 3],
) -> BTreeMap<String, CssRule> {
    maps.iter()
        .flat_map(|rules| rules.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|selector| {
            let [b, l, r] = maps.map(|rules| rules.get(selector));
            review
                .value(format!("css/{selector}"), "Stylesheet rule", &b, &l, &r)
                .cloned()
                .map(|rule| (selector.clone(), rule))
        })
        .collect()
}

fn merge_originals(
    review: &mut Review<'_>,
    project: &mut Project,
    snapshots: [&Snapshot; 3],
    forced: &BTreeMap<DomainDocumentId, usize>,
) -> Result<BTreeMap<CanonicalRelativePath, CanonicalResearchOriginal>, FormatError> {
    let maps = snapshots.map(|snapshot| &snapshot.project.research_originals);
    let mut originals = BTreeMap::new();
    for id in map_keys(maps) {
        let [b, l, r] = maps.map(|map| map.get(&id));
        let forced_side = [b, l, r]
            .into_iter()
            .flatten()
            .find_map(|metadata| forced.get(&metadata.document));
        let selected = if let Some(side) = forced_side {
            maps[*side].get(&id)
        } else {
            review.value(
                format!("original/{}", stable_id_text(id.as_bytes())),
                "Research original and source details",
                &b,
                &l,
                &r,
            )
        };
        if let Some(metadata) = selected {
            let path = CanonicalRelativePath::parse(format!(
                "research/originals/{}.bin",
                stable_id_text(id.as_bytes())
            ))?;
            let original = snapshots
                .into_iter()
                .find_map(|snapshot| {
                    (snapshot.project.research_originals.get(&id) == Some(metadata))
                        .then(|| snapshot.originals.get(&path))
                        .flatten()
                })
                .ok_or_else(|| invalid("merged research original is missing"))?;
            project.research_originals.insert(id, metadata.clone());
            originals.insert(path, original.clone());
        }
    }
    Ok(originals)
}

fn validate_node_metadata(project: &Project, inputs: [&Project; 3]) -> Result<(), FormatError> {
    for (id, node) in project.nodes.iter() {
        for field in node.metadata.keys() {
            if project.metadata.get(*field).is_none()
                && !inputs.iter().any(|input| {
                    input.metadata.get(*field).is_none()
                        && input
                            .nodes
                            .get(*id)
                            .is_some_and(|source| source.metadata.contains_key(field))
                })
            {
                return Err(invalid("merged metadata refers to a removed field"));
            }
        }
    }
    Ok(())
}

fn merge_chapter(
    review: &mut Review<'_>,
    document: DomainDocumentId,
    title: &str,
    [b, l, r]: [Option<&Chapter>; 3],
) -> Result<Option<Chapter>, FormatError> {
    if let Some(value) = three_way(&b, &l, &r) {
        return Ok(value.cloned());
    }
    if let (Some(b), Some(l), Some(r)) = (b, l, r)
        && let Some(chapter) = combine_chapter(b, l, r)
    {
        return Ok(Some(chapter));
    }
    let key = format!("chapter/{}", stable_id_text(document.as_bytes()));
    let previews = [b, l, r].map(|chapter| {
        chapter
            .map(chapter_preview)
            .unwrap_or_else(|| "Deleted".into())
    });
    let chosen = review.choose_with_inputs(
        key.clone(),
        &format!("{title} — text and notes"),
        previews,
        true,
        &[b, l, r],
    );
    review.chapter_versions(
        &key,
        [b, l, r].map(|chapter| {
            chapter
                .into_iter()
                .map(|chapter| rendered_chapter(title, chapter))
                .collect()
        }),
    );
    if let Some(conflict) = review.conflicts.get_mut(&key) {
        conflict.editable_plain_chapter = plain_chapter_versions([b, l, r]);
    }
    match chosen {
        Some(MergeSelection::Remote) => Ok(r.cloned()),
        Some(MergeSelection::EditedChapter { html, annotations }) => {
            let body = ProjectFormatCodec::default().decode_document(html.as_bytes())?;
            if !annotations.is_empty() && !verify_crossed_anchors(&body, annotations.iter())? {
                return Err(FormatError::InvalidAnnotations(
                    "edited chapter has an ambiguous or invalid note anchor".into(),
                ));
            }
            Ok(Some(Chapter {
                body,
                annotations: Some(annotations.clone()),
            }))
        }
        _ => Ok(l.cloned()),
    }
}

fn plain_chapter_versions(versions: [Option<&Chapter>; 3]) -> Option<String> {
    fn to_plain_text(chapter: &Chapter) -> Option<String> {
        if chapter
            .annotations
            .as_ref()
            .is_some_and(|notes| !notes.is_empty())
        {
            return None;
        }
        let mut paragraphs = Vec::new();
        for node in parse_html(chapter.body.as_html()).ok()? {
            let HtmlNode::Element {
                tag,
                attributes,
                children,
            } = node
            else {
                return None;
            };
            if tag != "p" || !attributes.is_empty() {
                return None;
            }
            let mut paragraph = String::new();
            for child in children {
                let HtmlNode::Text(text) = child else {
                    return None;
                };
                if text.contains(['\n', '\r']) {
                    return None;
                }
                paragraph.push_str(&text);
            }
            paragraphs.push(paragraph);
        }
        Some(paragraphs.join("\n"))
    }

    let [base, local, remote] = versions;
    to_plain_text(base?)?;
    to_plain_text(remote?)?;
    to_plain_text(local?)
}

fn chapter_preview(chapter: &Chapter) -> String {
    let notes = preview_notes(chapter);
    if notes.is_empty() {
        chapter.body.as_html().to_owned()
    } else {
        format!("{}\n\n{notes}", chapter.body.as_html())
    }
}

fn rendered_chapter(title: &str, chapter: &Chapter) -> MergeChapterPreview {
    MergeChapterPreview {
        title: title.to_owned(),
        html: chapter.body.as_html().to_owned(),
        notes: preview_notes(chapter),
    }
}

fn preview_notes(chapter: &Chapter) -> String {
    chapter
        .annotations
        .iter()
        .flatten()
        .map(|thread| {
            let quote = match &thread.anchor {
                AnnotationAnchor::Text { quote, .. } => quote.as_str(),
                AnnotationAnchor::Document { .. } => "Document note",
            };
            let messages = thread
                .messages
                .iter()
                .map(|message| message.body.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            format!("{quote}\n{messages}")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn combine_chapter(base: &Chapter, local: &Chapter, remote: &Chapter) -> Option<Chapter> {
    let body = three_way(&base.body, &local.body, &remote.body)?;
    let source = if body == &local.body { 1 } else { 2 };
    let maps = [base, local, remote].map(|chapter| {
        chapter
            .annotations
            .iter()
            .flatten()
            .map(|thread| (thread.id, thread))
            .collect::<BTreeMap<_, _>>()
    });
    let mut merged = Vec::new();
    let mut crossed = Vec::new();
    for id in map_keys(maps.each_ref()) {
        let [b, l, r] = maps.each_ref().map(|map| map.get(&id).copied());
        let selected = match three_way(&b, &l, &r) {
            Some(thread) => thread.map(Clone::clone),
            None => {
                let (Some(b), Some(l), Some(r)) = (b, l, r) else {
                    return None;
                };
                Some(combine_thread(b, l, r)?)
            }
        };
        if let Some(thread) = selected {
            if local.body != remote.body && maps[source].get(&id).copied() != Some(&thread) {
                crossed.push(thread.clone());
            }
            merged.push(thread);
        }
    }
    if !crossed.is_empty() && !verify_crossed_anchors(body, &crossed).ok()? {
        return None;
    }
    let has_sidecar = [base, local, remote]
        .iter()
        .any(|chapter| chapter.annotations.is_some());
    Some(Chapter {
        body: body.clone(),
        annotations: has_sidecar.then_some(merged),
    })
}

fn combine_thread(
    base: &AnnotationThread,
    local: &AnnotationThread,
    remote: &AnnotationThread,
) -> Option<AnnotationThread> {
    Some(AnnotationThread {
        id: base.id,
        messages: three_way(&base.messages, &local.messages, &remote.messages)?.clone(),
        resolved: *three_way(&base.resolved, &local.resolved, &remote.resolved)?,
        anchor: three_way(&base.anchor, &local.anchor, &remote.anchor)?.clone(),
        unknown_fields: three_way(
            &base.unknown_fields,
            &local.unknown_fields,
            &remote.unknown_fields,
        )?
        .clone(),
    })
}

/// Verify saved scalar ranges in the format shared with the editor. For
/// structures whose rendered offsets cannot be proven here, ask for review.
fn verify_crossed_anchors<'a>(
    body: &CanonicalDocument,
    threads: impl IntoIterator<Item = &'a AnnotationThread>,
) -> Result<bool, FormatError> {
    let anchors = threads
        .into_iter()
        .filter_map(|thread| match &thread.anchor {
            AnnotationAnchor::Document { .. } => None,
            anchor => Some(anchor),
        })
        .collect::<Vec<_>>();
    if anchors.is_empty() {
        return Ok(true);
    }
    let Some(text) = simple_anchor_text(body)? else {
        return Ok(false);
    };
    let scalars = text.chars().collect::<Vec<_>>();
    for anchor in anchors {
        let AnnotationAnchor::Text {
            start,
            end,
            quote,
            context_before,
            context_after,
            orphaned,
            ..
        } = anchor
        else {
            continue;
        };
        if *orphaned || quote.is_empty() {
            return Ok(false);
        }
        let (Ok(start), Ok(end)) = (usize::try_from(*start), usize::try_from(*end)) else {
            return Ok(false);
        };
        if scalars
            .get(start..end)
            .is_none_or(|part| part.iter().copied().ne(quote.chars()))
        {
            return Ok(false);
        }
        let before = context_before.chars().collect::<Vec<_>>();
        let after = context_after.chars().collect::<Vec<_>>();
        let context = before
            .iter()
            .copied()
            .chain(quote.chars())
            .chain(after.iter().copied())
            .collect::<Vec<_>>();
        if !scalars[..start].ends_with(&before)
            || !scalars[end..].starts_with(&after)
            || scalars
                .windows(context.len())
                .filter(|window| *window == context)
                .nth(1)
                .is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

impl CanonicalAnnotations {
    /// Rejects live note ranges outside a chapter when editor offsets can be
    /// derived from its canonical body. Orphaned ranges retain saved offsets.
    pub fn validate_ranges_in(&self, body: &CanonicalDocument) -> Result<(), FormatError> {
        validate_annotation_ranges(body, &self.typed_threads()?)
    }
}

fn validate_annotation_ranges(
    body: &CanonicalDocument,
    threads: &[AnnotationThread],
) -> Result<(), FormatError> {
    if !threads.iter().any(|thread| {
        matches!(
            thread.anchor,
            AnnotationAnchor::Text {
                orphaned: false,
                ..
            }
        )
    }) {
        return Ok(());
    }
    let Some(plain_text) = simple_anchor_text(body)? else {
        return Ok(());
    };
    let length = plain_text.chars().count() as u64;
    if threads.iter().any(|thread| {
        matches!(thread.anchor, AnnotationAnchor::Text { end, orphaned: false, .. } if end > length)
    }) {
        return Err(FormatError::InvalidAnnotations(
            "note anchor ends outside its chapter".into(),
        ));
    }
    Ok(())
}

fn simple_anchor_text(body: &CanonicalDocument) -> Result<Option<String>, FormatError> {
    // The native editor treats bodies without tags as literal plain text.
    if !body.as_html().contains('<') {
        return Ok(Some(body.as_html().to_owned()));
    }
    let nodes = parse_html(body.as_html())?;
    Ok(simple_block_text(&nodes))
}

fn simple_block_text(nodes: &[HtmlNode]) -> Option<String> {
    fn inline(nodes: &[HtmlNode], output: &mut String) -> Option<()> {
        for node in nodes {
            match node {
                HtmlNode::Text(text) => output.push_str(text),
                HtmlNode::Element { tag, .. } if tag == "br" => output.push('\n'),
                HtmlNode::Element { tag, children, .. }
                    if matches!(
                        tag.as_str(),
                        "strong" | "em" | "u" | "s" | "sup" | "sub" | "a" | "span"
                    ) =>
                {
                    inline(children, output)?;
                }
                _ => return None,
            }
        }
        Some(())
    }
    let mut blocks = Vec::new();
    for node in nodes {
        let HtmlNode::Element { tag, children, .. } = node else {
            return None;
        };
        let mut text = String::new();
        match tag.as_str() {
            "p" | "h1" | "h2" | "h3" | "blockquote" => inline(children, &mut text)?,
            "hr" => text.push('\u{fffc}'),
            _ => return None,
        }
        blocks.push(text);
    }
    Some(blocks.join("\n"))
}
#[cfg(test)]
#[path = "project_merge_contract_tests.rs"]
mod tests;
