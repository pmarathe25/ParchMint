use super::*;

const DOCUMENT: DomainDocumentId = DomainDocumentId::from_bytes([10; 16]);
const NODE: NodeId = NodeId::from_bytes([11; 16]);
const ROOT: NodeId = NodeId::manuscript_root();

fn base() -> Snapshot {
    let mut project = Project::new(ProjectId::default());
    project
        .nodes
        .try_insert_document(NODE, DOCUMENT, ROOT, 0, "Chapter")
        .unwrap();
    Snapshot {
        project,
        chapters: BTreeMap::from([(
            DOCUMENT,
            Chapter {
                body: body("<p>Original passage.</p>"),
                annotations: None,
            },
        )]),
        originals: BTreeMap::new(),
        css: BTreeMap::new(),
    }
}

fn body(html: &str) -> CanonicalDocument {
    ProjectFormatCodec::default()
        .decode_document(html.as_bytes())
        .unwrap()
}

fn input(encoding: CanonicalProjectEncoding) -> CanonicalInputSet {
    let mut resources = encoding
        .resources
        .into_iter()
        .map(|(path, resource)| (path, resource.bytes))
        .collect::<BTreeMap<_, _>>();
    let format_control =
        resources.remove(&CanonicalRelativePath::parse(".parchmint/format-version").unwrap());
    CanonicalInputSet {
        format_control,
        resources,
    }
}

fn plan(base: &Snapshot, local: &Snapshot, remote: &Snapshot) -> ProjectMergePlan {
    let codec = ProjectFormatCodec::default();
    let encode = |snapshot: &Snapshot| input(snapshot.encode(&codec).unwrap());
    codec
        .plan_merge(encode(base), encode(local), encode(remote))
        .unwrap()
}

fn resolve(
    plan: &ProjectMergePlan,
    choices: BTreeMap<MergeConflictKey, MergeSelection>,
) -> Snapshot {
    Snapshot::decode(
        &ProjectFormatCodec::default(),
        input(plan.resolve(&choices).unwrap()),
    )
    .unwrap()
}

#[test]
fn rename_and_formatting_edit_follow_the_document_id() {
    let base = base();
    let mut local = base.clone();
    let mut remote = base.clone();
    local.project.nodes.get_mut(NODE).unwrap().title = "New chapter title".into();
    remote.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p><em>Edited</em> passage.</p>");
    let plan = plan(&base, &local, &remote);
    assert!(plan.conflicts().is_empty());
    let merged = resolve(&plan, BTreeMap::new());
    assert_eq!(
        merged.project.nodes.get(NODE).unwrap().title,
        "New chapter title"
    );
    assert_eq!(merged.chapters[&DOCUMENT], remote.chapters[&DOCUMENT]);
}

#[test]
fn competing_chapter_edits_offer_both_originals_and_validated_manual_content() {
    let base = base();
    let mut local = base.clone();
    let mut remote = base.clone();
    local.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p>Local text.</p>");
    remote.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p><strong>Remote text.</strong></p>");
    let plan = plan(&base, &local, &remote);
    let [conflict] = plan.conflicts() else {
        panic!("expected a chapter conflict")
    };
    assert!(conflict.allows_edited_chapter);
    assert!(conflict.editable_plain_chapter().is_none());
    assert!(conflict.local.contains("Local text."));
    assert!(conflict.remote.contains("<strong>Remote text."));
    assert!(matches!(
        plan.resolve(&BTreeMap::new()),
        Err(MergeError::MissingChoice(_))
    ));
    let choice = |selection| BTreeMap::from([(conflict.key.clone(), selection)]);
    let merged = resolve(&plan, choice(MergeSelection::Remote));
    assert_eq!(merged.chapters[&DOCUMENT], remote.chapters[&DOCUMENT]);
    let merged = resolve(
        &plan,
        choice(MergeSelection::EditedChapter {
            html: "<p>Combined chapter.</p>".into(),
            annotations: vec![],
        }),
    );
    assert_eq!(
        merged.chapters[&DOCUMENT].body.as_html(),
        "<p>Combined chapter.</p>"
    );
    assert!(matches!(
        plan.resolve(&choice(MergeSelection::EditedChapter {
            html: "<script>bad</script>".into(),
            annotations: vec![],
        })),
        Err(MergeError::InvalidResult(_)),
    ));
}

#[test]
fn competing_outline_changes_offer_valid_sides_when_the_merged_outline_has_a_cycle() {
    let mut base = base();
    let a = NodeId::from_bytes([21; 16]);
    let b = NodeId::from_bytes([22; 16]);
    base.project
        .nodes
        .try_insert_group(a, ROOT, 1, "A")
        .unwrap();
    base.project
        .nodes
        .try_insert_group(b, ROOT, 2, "B")
        .unwrap();
    let mut local = base.clone();
    let mut remote = base.clone();
    local.project.nodes.get_mut(NODE).unwrap().title = "Local title".into();
    remote.project.nodes.get_mut(NODE).unwrap().title = "Remote title".into();
    local.project = parchmint_domain::apply_project_command(
        &local.project,
        local.project.revision,
        parchmint_domain::ProjectCommand::move_node(a, b, 0),
    )
    .unwrap()
    .project;
    remote.project = parchmint_domain::apply_project_command(
        &remote.project,
        remote.project.revision,
        parchmint_domain::ProjectCommand::move_node(b, a, 0),
    )
    .unwrap()
    .project;
    let plan = plan(&base, &local, &remote);
    let [conflict] = plan.conflicts() else {
        panic!("expected a project-wide conflict")
    };
    assert_eq!(conflict.key, "project");
    for (choice, expected) in [
        (MergeSelection::Local, local),
        (MergeSelection::Remote, remote),
    ] {
        let merged = resolve(&plan, BTreeMap::from([(conflict.key.clone(), choice)]));
        assert_eq!(merged.project.nodes, expected.project.nodes);
    }
}

fn text_note(quote: &str, start: u64, end: u64) -> AnnotationThread {
    AnnotationThread {
        id: [5; 16],
        messages: vec![AnnotationMessage {
            id: [6; 16],
            body: "Keep this note.".into(),
            unknown_fields: BTreeMap::new(),
        }],
        resolved: false,
        anchor: AnnotationAnchor::Text {
            block: [7; 16],
            start,
            end,
            quote: quote.into(),
            context_before: String::new(),
            context_after: " ".into(),
            orphaned: false,
            unknown_fields: BTreeMap::new(),
        },
        unknown_fields: BTreeMap::new(),
    }
}

#[test]
fn notes_cross_text_edits_only_when_range_and_context_still_match() {
    let base = base();
    let mut local = base.clone();
    let mut remote = base.clone();
    let note = text_note("Original", 0, 8);
    remote.chapters.get_mut(&DOCUMENT).unwrap().annotations = Some(vec![note.clone()]);
    local.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p><em>Original</em> wording.</p>");
    let compatible = plan(&base, &local, &remote);
    assert!(compatible.conflicts().is_empty());
    let merged = resolve(&compatible, BTreeMap::new());
    assert_eq!(merged.chapters[&DOCUMENT].annotations, Some(vec![note]));
    assert_eq!(
        merged.chapters[&DOCUMENT].body,
        local.chapters[&DOCUMENT].body
    );
    local.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p>Original Original wording.</p>");
    let repeated = plan(&base, &local, &remote);
    assert_eq!(repeated.conflicts().len(), 1);
    assert!(repeated.conflicts()[0].remote.contains("Keep this note."));
    local.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p>Rewritten wording.</p>");
    assert_eq!(plan(&base, &local, &remote).conflicts().len(), 1);
}

#[test]
fn note_message_edits_require_a_verified_anchor_even_with_an_unchanged_range() {
    let mut base = base();
    let note = text_note("Original", 0, 8);
    base.chapters.get_mut(&DOCUMENT).unwrap().annotations = Some(vec![note]);
    let mut local = base.clone();
    local.chapters.get_mut(&DOCUMENT).unwrap().body = body("<p>Original Original wording.</p>");
    let mut remote = base.clone();
    remote
        .chapters
        .get_mut(&DOCUMENT)
        .unwrap()
        .annotations
        .as_mut()
        .unwrap()[0]
        .messages[0]
        .body = "Changed note message.".into();
    assert_eq!(plan(&base, &local, &remote).conflicts().len(), 1);
}

fn deleted_chapter(base: &Snapshot) -> Snapshot {
    let mut deleted = base.clone();
    let node = deleted.project.nodes.get(NODE).unwrap().clone();
    deleted.project.nodes = OrderedTree::new_project();
    deleted.chapters.clear();
    deleted.project.deleted.insert(
        NODE,
        DeletionTombstone {
            node_id: NODE,
            title: node.title.clone(),
            kind: node.kind,
            section: ProjectSection::Manuscript,
            former_parent: ROOT,
            former_index: 0,
            deleted_at_unix_millis: 10,
            restoring_checkpoint: None,
            subtree: vec![DeletedNodeSnapshot {
                node,
                parent: Some(ROOT),
                children: vec![],
            }],
        },
    );
    deleted
}

#[test]
fn deletion_can_win_or_retain_an_edited_chapter_with_its_original_id() {
    let base = base();
    let mut rewrite = base.clone();
    rewrite.chapters.get_mut(&DOCUMENT).unwrap().body =
        body("<p><strong>Original</strong> replacement.</p>");
    rewrite.chapters.get_mut(&DOCUMENT).unwrap().annotations =
        Some(vec![text_note("Original", 0, 8)]);
    let deleted = deleted_chapter(&base);
    for (local, remote, choose_deleted, choose_edited) in [
        (
            &deleted,
            &rewrite,
            MergeSelection::Local,
            MergeSelection::Remote,
        ),
        (
            &rewrite,
            &deleted,
            MergeSelection::Remote,
            MergeSelection::Local,
        ),
    ] {
        let plan = plan(&base, local, remote);
        let [conflict] = plan.conflicts() else {
            panic!("expected a deletion conflict")
        };
        let choice = |side| BTreeMap::from([(conflict.key.clone(), side)]);
        let deletion = resolve(&plan, choice(choose_deleted));
        assert!(deletion.chapters.is_empty());
        assert_eq!(deletion.project.deleted, deleted.project.deleted);
        let retained = resolve(&plan, choice(choose_edited));
        assert!(retained.project.deleted.is_empty());
        assert_eq!(
            retained.project.nodes.get(NODE).unwrap().kind,
            NodeKind::Document(DOCUMENT)
        );
        assert_eq!(retained.chapters[&DOCUMENT], rewrite.chapters[&DOCUMENT]);
    }
    let automatic = plan(&base, &deleted, &base);
    assert!(automatic.conflicts().is_empty());
    assert_eq!(
        resolve(&automatic, BTreeMap::new()).project.deleted,
        deleted.project.deleted
    );
}

#[test]
fn sibling_orders_require_a_unique_compatible_combination() {
    let ids = BTreeSet::from([1, 2, 3, 4]);
    let mut review = Review::default();
    assert_eq!(
        merge_order(
            &mut review,
            &ids,
            [vec![1, 2, 3, 4], vec![2, 1, 3, 4], vec![1, 2, 4, 3]],
            "order".into(),
            "Order"
        ),
        vec![2, 1, 4, 3],
    );
    assert!(review.conflicts.is_empty());
    merge_order(
        &mut review,
        &ids,
        [vec![1, 2, 3, 4], vec![2, 1, 3, 4], vec![1, 3, 2, 4]],
        "order".into(),
        "Order",
    );
    assert_eq!(review.conflicts.len(), 1);
}

fn attach(snapshot: &mut Snapshot, filename: &str, bytes: &[u8]) {
    let id = ResearchSourceId::from_bytes([13; 16]);
    let path = CanonicalRelativePath::parse(format!(
        "research/originals/{}.bin",
        stable_id_text(id.as_bytes())
    ))
    .unwrap();
    snapshot.project.research_originals.insert(
        id,
        ResearchOriginal {
            document: DOCUMENT,
            filename: filename.into(),
            media_type: "application/octet-stream".into(),
            source_url: None,
            retrieved_at_unix_seconds: 0,
            byte_length: bytes.len() as u64,
            sha256: *ContentHash::of_bytes(bytes).as_bytes(),
        },
    );
    snapshot.originals.insert(
        path.clone(),
        CanonicalResearchOriginal::new(path, bytes.to_vec()).unwrap(),
    );
}

#[test]
fn competing_originals_keep_metadata_and_bytes_together() {
    let mut base = base();
    attach(&mut base, "base.bin", &[0, 0xff]);
    let mut local = base.clone();
    let mut remote = base.clone();
    attach(&mut local, "local.bin", &[1, 0xff]);
    attach(&mut remote, "remote.bin", &[2, 0xfe]);
    let plan = plan(&base, &local, &remote);
    let [conflict] = plan.conflicts() else {
        panic!("expected an original conflict")
    };
    assert!(conflict.local.contains("local.bin"));
    assert!(conflict.remote.contains("remote.bin"));
    for (choice, expected) in [
        (MergeSelection::Local, local),
        (MergeSelection::Remote, remote),
    ] {
        let merged = resolve(&plan, BTreeMap::from([(conflict.key.clone(), choice)]));
        assert_eq!(
            merged.project.research_originals,
            expected.project.research_originals
        );
        assert_eq!(merged.originals, expected.originals);
    }
}
