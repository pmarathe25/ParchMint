use std::{fs, path::Path};

use parchmint_desktop::{
    DesktopInteractionHarness, HarnessKey, HarnessTarget, HarnessWindow, LaunchRequest,
    ProductionControls, RibbonDestination,
};
use parchmint_ui_driver::{IsolatedRun, create_document};

const PROJECT: HarnessWindow = HarnessWindow::Project;
const REPOSITORY: &str = "novelist/disposable-story";
const CHAPTER: &str = "The tower";
const SIBLING: &str = "The harbor";
const COMMON: &str = "The lantern flickered.";
const PUBLISHED: &str = "The north tower lit up.";
const LOCAL: &str = "The south tower lit up.";
const COMBINED: &str = "Both towers lit up at dawn.";
const UNRELATED: &str = "A ship appeared by the harbor.";

fn launch(
    profile: &Path,
    request: LaunchRequest,
    controls: &ProductionControls,
) -> DesktopInteractionHarness {
    DesktopInteractionHarness::launch_with_controls(profile, request, controls.clone()).unwrap()
}

#[track_caller]
fn click(harness: &DesktopInteractionHarness, label: &str) {
    harness.click_text(PROJECT, label).unwrap();
}

#[track_caller]
fn assert_visible(harness: &DesktopInteractionHarness, label: &str) {
    assert!(
        harness.text_is_visible(PROJECT, label).unwrap(),
        "{label:?} should be visible"
    );
}

#[track_caller]
fn assert_absent(harness: &DesktopInteractionHarness, label: &str) {
    assert!(
        !harness.contains_text(PROJECT, label).unwrap(),
        "{label:?} should stay hidden"
    );
}

fn menu(harness: &DesktopInteractionHarness, item: &str) {
    harness
        .click_target(PROJECT, HarnessTarget::ProjectMenu)
        .unwrap();
    click(harness, item);
}

fn create_project(harness: &DesktopInteractionHarness, project: &Path) {
    menu(harness, "Create Project");
    harness
        .type_into(PROJECT, "Project title", "Tower story")
        .unwrap();
    harness
        .type_into(PROJECT, "Project destination", project.to_string_lossy())
        .unwrap();
    click(harness, "Create and Open");
}

fn open_project_copy(harness: &DesktopInteractionHarness, parent: &Path, selection: &str) {
    fs::create_dir_all(parent).unwrap();
    menu(harness, "Open from GitHub");
    click(harness, REPOSITORY);
    if selection != "Open published version" {
        assert!(!harness.contains_text(PROJECT, selection).unwrap());
        click(harness, "Recover a draft");
    }
    harness.set_next_path_selection(parent);
    click(harness, selection);
}

fn route(harness: &DesktopInteractionHarness, destination: RibbonDestination) {
    harness
        .click_target(PROJECT, HarnessTarget::Ribbon(destination))
        .unwrap();
}

fn open_chapter(harness: &DesktopInteractionHarness, title: &str) {
    route(harness, RibbonDestination::Editor);
    let chapter = harness.hierarchy_node(title).unwrap();
    harness.click_hierarchy_node(PROJECT, chapter).unwrap();
}

fn write(harness: &DesktopInteractionHarness, chapter: &str, prose: &str) {
    open_chapter(harness, chapter);
    harness
        .replace_target(PROJECT, HarnessTarget::EditorPrimary, prose)
        .unwrap();
    harness.press_command_key(PROJECT, 's').unwrap();
}

fn close(harness: DesktopInteractionHarness) {
    harness.close(PROJECT).unwrap();
    if harness.has_window(PROJECT).unwrap()
        && harness
            .text_is_visible(PROJECT, "Close project anyway")
            .unwrap()
    {
        click(&harness, "Close project anyway");
    }
    harness.shutdown().unwrap();
}

fn chapter_contains(harness: &DesktopInteractionHarness, title: &str, expected: &str) {
    open_chapter(harness, title);
    let body = harness.active_editor_body().unwrap();
    assert!(body.contains(expected), "expected {expected:?} in {body:?}");
}

fn head(harness: &DesktopInteractionHarness) -> String {
    route(harness, RibbonDestination::History);
    harness.history_checkpoints().unwrap()[0].id.clone()
}

fn capture(harness: &DesktopInteractionHarness, label: &str) {
    if let Some(path) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(PROJECT, Path::new(&path).join(label))
            .unwrap();
    }
}

#[test]
fn github_handoff_preserves_restartable_review_and_both_history_originals() {
    let run = IsolatedRun::new("github-handoff").unwrap();
    let root = run.root();
    let controls = ProductionControls::default();
    controls
        .set_github_remote(&root.join("remote.git"), REPOSITORY.into())
        .unwrap();

    let first_project = root.join("tower-story");
    let first = launch(
        &root.join("profile-a"),
        LaunchRequest::launcher(),
        &controls,
    );
    create_project(&first, &first_project);
    create_document(&first, "Manuscript", SIBLING);
    create_document(&first, "Manuscript", CHAPTER);
    write(&first, CHAPTER, "The lantern was dark.");

    route(&first, RibbonDestination::Settings);
    click(&first, "Dark");
    route(&first, RibbonDestination::Editor);
    first.resize(PROJECT, 1280.0, 720.0).unwrap();
    menu(&first, "Connect GitHub");
    assert_visible(&first, REPOSITORY);
    assert_visible(&first, "Options");
    let upload_notice = "Connecting uploads your saved project history to this repository.";
    assert_absent(&first, upload_notice);
    let picker_options = [
        "New private repository…",
        "Repository access",
        "What sync includes",
    ];
    for label in ["Sign in to GitHub", "Find a repository", "Repository name"]
        .into_iter()
        .chain(picker_options)
    {
        assert_absent(&first, label);
    }
    capture(&first, "github-picker-dark-compact");

    click(&first, "Options");
    for label in picker_options {
        assert_visible(&first, label);
    }
    capture(&first, "github-picker-options-dark-compact");
    click(&first, "What sync includes");
    assert_visible(&first, "What sync includes");
    assert_absent(&first, REPOSITORY);
    capture(&first, "github-scope-dark-compact");
    click(&first, "Back");
    assert_visible(&first, "Repository options");
    click(&first, "New private repository…");
    assert_visible(&first, "Create a private repository");
    assert_visible(&first, "Repository name");
    first.type_focused(PROJECT, "another-story").unwrap();
    assert_visible(&first, "another-story");
    capture(&first, "github-create-dark-compact");
    click(&first, "Back");
    assert_visible(&first, "Repository options");
    assert_absent(&first, "another-story");
    click(&first, "Repository access");
    assert_visible(&first, "Grant repository access");
    click(&first, "Refresh repositories");
    assert_absent(&first, "Grant repository access");
    click(&first, REPOSITORY);
    assert_visible(&first, "Connect repository");
    first.press_key(PROJECT, HarnessKey::Escape).unwrap();

    route(&first, RibbonDestination::Settings);
    click(&first, "Light");
    route(&first, RibbonDestination::Editor);
    first.resize(PROJECT, 1440.0, 900.0).unwrap();
    // Closing after selecting a row leaves the project disconnected.
    menu(&first, "Connect GitHub");
    click(&first, "Connect repository");
    assert_visible(&first, "Connect GitHub");
    assert_absent(&first, "GitHub Sync");
    click(&first, REPOSITORY);
    assert_visible(&first, upload_notice);
    capture(&first, "github-picker-selected-light");
    click(&first, "Connect repository");
    assert_visible(&first, "GitHub Sync");
    assert_visible(&first, REPOSITORY);
    assert_visible(&first, "Saved on this device");
    click(&first, "Sync now");
    assert_visible(&first, "Synced");
    assert_absent(&first, "Disconnect…");
    capture(&first, "github-sync-light");
    click(&first, "Close");

    let second_profile = root.join("profile-b");
    let second_parent = root.join("second-copy");
    let second_project = second_parent.join("disposable-story");
    let second = launch(&second_profile, LaunchRequest::launcher(), &controls);
    fs::create_dir_all(&second_parent).unwrap();
    menu(&second, "Open from GitHub");
    assert_visible(&second, "Repository access");
    for label in [
        "Sign in to GitHub",
        "Find a repository",
        "Options",
        "New private repository…",
        "What sync includes",
    ] {
        assert_absent(&second, label);
    }
    click(&second, REPOSITORY);
    click(&second, "Back to repositories");
    assert_absent(&second, "Open published version");
    click(&second, REPOSITORY);
    assert_visible(&second, "Open published version");
    capture(&second, "github-open-published");
    second.set_next_path_selection(&second_parent);
    click(&second, "Open published version");
    chapter_contains(&second, CHAPTER, "The lantern was dark.");

    write(&first, CHAPTER, COMMON);
    first.probe_github(PROJECT).unwrap();
    second.hold_completions().unwrap();
    second.probe_github(PROJECT).unwrap();
    assert!(
        second
            .text_is_visible(PROJECT, "Applying saved changes from GitHub…")
            .unwrap()
    );
    second
        .type_focused(PROJECT, "Text typed during adoption")
        .expect_err("adoption interlocks all underlying project input");
    second.release_completions(true).unwrap();
    let adopted_body = second.active_editor_body().unwrap();
    assert!(adopted_body.contains(COMMON), "{adopted_body}");
    assert!(
        !adopted_body.contains("Text typed during adoption"),
        "{adopted_body}"
    );

    write(&first, CHAPTER, PUBLISHED);
    write(&second, CHAPTER, LOCAL);
    let published_id = head(&first);
    first.probe_github(PROJECT).unwrap();
    second.probe_github(PROJECT).unwrap();
    menu(&second, "GitHub Sync");
    assert!(
        second
            .text_is_visible(PROJECT, "Both drafts backed up")
            .unwrap()
    );
    capture(&second, "github-review");
    for label in ["Common base", "Use this draft", "Use published version"] {
        assert!(second.text_is_visible(PROJECT, label).unwrap(), "{label}");
    }
    click(&second, "Edit combined chapter");
    second
        .replace_target(PROJECT, HarnessTarget::GitHubCombinedChapter, COMBINED)
        .unwrap();
    capture(&second, "github-combined-draft");
    click(&second, "Save combined draft");
    click(&second, "Decide later");

    open_chapter(&second, SIBLING);
    second
        .type_into_target(PROJECT, HarnessTarget::EditorPrimary, UNRELATED)
        .unwrap();
    close(second);
    close(first);

    let second = launch(
        &second_profile,
        LaunchRequest::open(&second_project),
        &controls,
    );
    let draft_id = head(&second);
    second.probe_github(PROJECT).unwrap();
    menu(&second, "GitHub Sync");
    assert_visible(&second, "Edit combined chapter");
    capture(&second, "github-review-resumed");
    click(&second, "Decide later");

    // Discover both backed-up drafts using a profile with no original project.
    for (copy, selection, expected) in [
        (
            "published",
            format!("Recover published draft {}", &published_id[..12]),
            PUBLISHED,
        ),
        ("draft", format!("Recover draft {}", &draft_id[..12]), LOCAL),
    ] {
        let recovery = launch(
            &root.join(format!("profile-c-{copy}")),
            LaunchRequest::launcher(),
            &controls,
        );
        open_project_copy(&recovery, &root.join(format!("recover-{copy}")), &selection);
        chapter_contains(&recovery, CHAPTER, expected);
        close(recovery);
    }

    menu(&second, "GitHub Sync");
    click(&second, "Apply review");
    assert!(second.text_is_visible(PROJECT, "Synced").unwrap());
    click(&second, "Close");
    chapter_contains(&second, CHAPTER, COMBINED);
    chapter_contains(&second, SIBLING, UNRELATED);
    close(second);

    let clean = launch(
        &root.join("profile-d"),
        LaunchRequest::launcher(),
        &controls,
    );
    open_project_copy(
        &clean,
        &root.join("combined-copy"),
        "Open published version",
    );
    chapter_contains(&clean, CHAPTER, COMBINED);
    let combined_id = head(&clean);
    for (action, expected) in [("Published version", PUBLISHED), ("Other draft", LOCAL)] {
        clean
            .click_history_checkpoint_by_id(PROJECT, &combined_id)
            .unwrap();
        click(&clean, "View originals");
        assert_visible(&clean, "Original versions");
        if action == "Published version" {
            capture(&clean, "github-history-originals");
        }
        click(&clean, action);
        click(&clean, "Restore original…");
        clean
            .click_text(PROJECT, "Restore project")
            .unwrap_or_else(|error| panic!("{action}: {error}"));
        chapter_contains(&clean, CHAPTER, expected);
        route(&clean, RibbonDestination::History);
        assert!(
            clean
                .history_checkpoints()
                .unwrap()
                .iter()
                .any(|entry| entry.id == combined_id)
        );
    }
    menu(&clean, "GitHub Sync");
    click(&clean, "Connection options");
    click(&clean, "Disconnect…");
    click(&clean, "Cancel");
    assert_visible(&clean, REPOSITORY);
    click(&clean, "Disconnect…");
    click(&clean, "Disconnect GitHub");
    assert_visible(&clean, "GitHub disconnected");
    click(&clean, "Close");
    chapter_contains(&clean, CHAPTER, LOCAL);
    close(clean);
}
