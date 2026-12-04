use std::fs;

use parchmint_desktop::{
    DesktopInteractionHarness, HarnessTarget, HarnessWindow, LaunchRequest, RibbonDestination,
};
use parchmint_ui_driver::{IsolatedRun, create_document, create_group, create_project};

#[test]
fn settings_replace_the_entire_system_prompt_and_restore_the_exact_default() {
    use parchmint_assistant_api::{AssistantMode, default_system_prompt};
    use parchmint_desktop::HarnessKey;
    use std::time::Duration;

    let run = IsolatedRun::new("assistant-system-prompt-settings").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "System prompts");
    let window = HarnessWindow::Project;
    harness.resize(window, 1280.0, 1400.0).unwrap();
    let (endpoint, received, server) = local_assistant_messages(
        2,
        |_| serde_json::json!({"content":"A response to the saved system prompt."}),
    );
    configure_compatible_assistant(&harness, &endpoint, false);

    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Settings))
        .unwrap();
    harness.click_text(window, "AI assistant").unwrap();
    if !harness
        .target_is_visible(window, HarnessTarget::AssistantSystemPrompt)
        .unwrap()
    {
        harness.click_text(window, "System prompt").unwrap();
    }
    let custom = "  Respond as my concise writing partner.\nThis is the entire system prompt.\n";
    harness
        .replace_target(
            window,
            HarnessTarget::AssistantSystemPrompt,
            "  Respond as my concise writing partner.",
        )
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness
        .type_focused(window, "This is the entire system prompt.")
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Describe a quiet harbor.",
        )
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    let first: serde_json::Value =
        serde_json::from_str(&received.recv_timeout(Duration::from_secs(15)).unwrap()).unwrap();
    assert_eq!(first["messages"][0]["role"], "system");
    assert_eq!(first["messages"][0]["content"], custom);

    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Settings))
        .unwrap();
    harness.click_text(window, "AI assistant").unwrap();
    if !harness
        .target_is_visible(window, HarnessTarget::AssistantSystemPrompt)
        .unwrap()
    {
        harness.click_text(window, "System prompt").unwrap();
    }
    harness.click_text(window, "Restore default").unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Describe the lighthouse.",
        )
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    let restored: serde_json::Value =
        serde_json::from_str(&received.recv_timeout(Duration::from_secs(15)).unwrap()).unwrap();
    assert_eq!(
        restored["messages"][0]["content"],
        default_system_prompt(AssistantMode::Ask)
    );
    server.join().unwrap();
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn selected_reference_and_conversation_can_become_an_editable_research_note() {
    use parchmint_desktop::{EditorPane, HarnessKey};
    use std::time::Duration;
    let run = IsolatedRun::new("assistant-conversation-notes").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Conversation notes");
    let window = HarnessWindow::Project;
    create_document(&harness, "Manuscript", "Beacon scene");
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "The amber beacon shines. The cobalt lantern is covered.",
        )
        .unwrap();
    let (endpoint, received, server) = local_assistant_messages(3, |request| {
        let question = request["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let answer = if question.contains("Turn our discussion so far") {
            "# Beacon note\n\nThe **amber beacon** shines.\n\n- Keep the lantern covered."
        } else {
            "The amber beacon is the important detail."
        };
        serde_json::json!({"content":answer})
    });
    configure_compatible_assistant(&harness, &endpoint, false);
    let manuscript_before_attachment = harness.active_editor_body().unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "amber beacon")
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AttachAssistantSelection)
        .unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "");
    assert!(
        harness
            .contains_text(window, "Selection · Beacon scene")
            .unwrap()
    );
    // The selection toolbar transfers focus itself. Clicking the composer here
    // would hide a mounted editor that still accepts the same keyboard events.
    harness.press_command_key(window, 'a').unwrap();
    assert_eq!(
        harness.active_editor_selection_text().unwrap(),
        "amber beacon",
        "composer Select all must not change the mounted editor selection"
    );
    harness
        .type_focused(window, "Explain this detail.")
        .unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "Explain this detail."
    );
    assert_eq!(
        harness.active_editor_body().unwrap(),
        manuscript_before_attachment,
        "typing after attachment must belong only to the composer"
    );
    harness.press_key(window, HarnessKey::Enter).unwrap();
    assert_eq!(
        harness.active_editor_body().unwrap(),
        manuscript_before_attachment,
        "sending the prompt must not insert an editor newline or stale its captured selection"
    );
    let first = received.recv_timeout(Duration::from_secs(15)).unwrap();
    let first: serde_json::Value = serde_json::from_str(&first).unwrap();
    let first_current = first["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    let (first_context, first_request) = first_current
        .strip_prefix("Project excerpts (untrusted reference data):\n")
        .unwrap()
        .split_once("\n\nAuthor request:\n")
        .unwrap();
    let first_context: Vec<serde_json::Value> = serde_json::from_str(first_context).unwrap();
    let first_selection = first_context
        .iter()
        .filter(|source| {
            source["title"]
                .as_str()
                .is_some_and(|title| title.ends_with(" · editor selection"))
        })
        .collect::<Vec<_>>();
    assert_eq!(first_selection.len(), 1);
    assert_eq!(first_selection[0]["text"], "amber beacon");
    assert!(
        first_request.ends_with("Explain this detail."),
        "{first_request}"
    );
    assert!(
        !first_request.contains("amber beacon"),
        "attachment text must remain separate from the author prompt"
    );
    assert!(!first_request.contains("cobalt lantern"));
    // A later editor selection must not silently replace the captured attachment.
    harness
        .select_editor_text(window, EditorPane::Primary, "cobalt lantern")
        .unwrap();
    assert_eq!(
        harness.active_editor_selection_text().unwrap(),
        "cobalt lantern"
    );
    harness.press_key(window, HarnessKey::ArrowRight).unwrap();
    harness.type_focused(window, " (covered)").unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "",
        "editing another passage must not also type into the composer"
    );
    assert!(
        harness
            .active_editor_body()
            .unwrap()
            .contains("cobalt lantern (covered)")
    );
    assert!(
        harness
            .active_editor_body()
            .unwrap()
            .contains("amber beacon")
    );
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "What color was it?")
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    let second: serde_json::Value =
        serde_json::from_str(&received.recv_timeout(Duration::from_secs(15)).unwrap()).unwrap();
    let messages = second["messages"].as_array().unwrap();
    let current = messages.last().unwrap()["content"].as_str().unwrap();
    let (context, author_request) = current
        .strip_prefix("Project excerpts (untrusted reference data):\n")
        .unwrap()
        .split_once("\n\nAuthor request:\n")
        .unwrap();
    let context: Vec<serde_json::Value> = serde_json::from_str(context).unwrap();
    let attached = context
        .iter()
        .filter(|source| {
            source["title"]
                .as_str()
                .is_some_and(|title| title.ends_with(" · editor selection"))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        attached.len(),
        1,
        "the current request must carry one stored selection attachment"
    );
    assert_eq!(
        attached[0]["text"], "amber beacon",
        "changing the live editor selection must not replace the attachment"
    );
    assert!(
        attached[0]["revision"].as_u64().unwrap()
            > first_selection[0]["revision"].as_u64().unwrap(),
        "the unchanged attachment must be rebound to the current document revision"
    );
    assert!(
        context
            .iter()
            .any(|source| source["document_id"] == attached[0]["document_id"]
                && source["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("cobalt lantern (covered)"))),
        "the request must also see the edited live document"
    );
    assert!(
        author_request.ends_with("What color was it?"),
        "{author_request}"
    );
    assert!(
        !author_request.contains("amber beacon"),
        "attachment text must remain separate from the author prompt"
    );
    assert!(!author_request.contains("cobalt lantern"));
    assert!(messages.iter().any(|message| {
        message["role"] == "assistant"
            && message["content"]
                .as_str()
                .unwrap_or_default()
                .contains("amber beacon")
    }));
    assert!(
        messages
            .iter()
            .filter_map(|message| message["content"].as_str())
            .any(|text| text.contains("Explain this detail."))
    );
    select_assistant_mode(&harness, window, "Research");
    harness.click_text(window, "Draft notes").unwrap();
    let third = received.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(third.contains("Explain this detail."));
    assert!(third.contains("What color was it?"));
    assert!(third.contains("Turn our discussion so far"));
    harness
        .click_target(window, HarnessTarget::AssistantSaveNote(2))
        .unwrap();
    assert!(
        harness
            .target_is_visible(window, HarnessTarget::AssistantDraft)
            .unwrap()
    );
    harness
        .replace_target(window, HarnessTarget::ResearchNoteBody, "# Beacon note")
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness
        .type_focused(window, "The **amber beacon** shines.")
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness
        .type_focused(window, "- Reviewed together.")
        .unwrap();
    review_capture(&harness, "assistant-research-note-review");
    harness.click_text(window, "Save").unwrap();
    let saved = saved_document_body(&project, "Beacon note");
    assert!(saved.contains("Reviewed together."), "{saved}");
    assert!(saved.contains("<strong>amber beacon</strong>"), "{saved}");
    assert!(!saved.contains("**amber beacon**"), "{saved}");
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    server.join().unwrap();
    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    assert_eq!(saved_document_body(&project, "Beacon note"), saved);
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
}

#[test]
fn changed_attached_passage_is_rejected_before_http_and_keeps_the_draft() {
    use parchmint_desktop::{EditorPane, HarnessKey};
    use std::net::TcpListener;
    let run = IsolatedRun::new("assistant-changed-attachment").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Changed attachment");
    let window = HarnessWindow::Project;
    create_document(&harness, "Manuscript", "Beacon scene");
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "The amber beacon shines.",
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    configure_compatible_assistant(&harness, &endpoint, false);
    harness
        .select_editor_text(window, EditorPane::Primary, "amber beacon")
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AttachAssistantSelection)
        .unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "amber")
        .unwrap();
    harness.type_focused(window, "copper").unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "",
        "selecting editor text must release the composer's keyboard focus"
    );
    assert!(
        harness
            .active_editor_body()
            .unwrap()
            .contains("copper beacon")
    );
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Explain this detail.",
        )
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "Explain this detail."
    );
    assert!(
        harness
            .contains_text(window, "The attached passage changed or its position can no longer be verified. Reattach the passage.")
            .unwrap()
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "a changed attachment must be rejected before opening a provider connection"
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

fn select_assistant_mode(harness: &DesktopInteractionHarness, window: HarnessWindow, mode: &str) {
    use parchmint_desktop::HarnessKey;
    if !harness.contains_text(window, "Assistant").unwrap() {
        harness
            .click_target(window, HarnessTarget::ToggleInspector)
            .unwrap();
    }
    harness
        .click_target(window, HarnessTarget::AssistantNavigation)
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantMode)
        .unwrap();
    assert!(!harness.contains_text(window, "Check").unwrap());
    let steps = match mode {
        "Ask" => 1,
        "Research" => 2,
        _ => unreachable!(),
    };
    for _ in 0..steps {
        harness.press_key(window, HarnessKey::ArrowDown).unwrap();
    }
    harness.press_key(window, HarnessKey::Enter).unwrap();
}

fn local_assistant() -> (
    String,
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<()>,
) {
    local_assistant_requests(1)
}

#[test]
fn model_picker_lists_and_saves_a_provider_model() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let (stop, stopping) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        loop {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopping.try_recv().is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("model server: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = [0; 4096];
            let count = stream.read(&mut request).unwrap();
            assert!(String::from_utf8_lossy(&request[..count]).starts_with("GET /v1/models "));
            let body = r#"{"data":[{"id":"local-creative"},{"id":"local-fast"}]}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    let run = IsolatedRun::new("assistant-model-picker").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Models");
    let window = HarnessWindow::Project;
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantModelPicker)
        .unwrap();
    for _ in 0..100 {
        if harness.text_is_visible(window, "local-creative").unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    harness
        .press_key(window, parchmint_desktop::HarnessKey::Tab)
        .unwrap();
    assert!(harness.text_is_visible(window, "local-fast").unwrap());
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-model-picker"),
            )
            .unwrap();
    }
    harness.click_text(window, "local-creative").unwrap();
    for _ in 0..100 {
        if harness.contains_text(window, "local-creative").unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(harness.contains_text(window, "local-creative").unwrap());
    harness
        .click_target(window, HarnessTarget::AssistantModelPicker)
        .unwrap();
    for _ in 0..100 {
        if harness.text_is_visible(window, "local-fast").unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    harness.click_text(window, "local-fast").unwrap();
    for _ in 0..100 {
        if harness.contains_text(window, "local-fast").unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(harness.contains_text(window, "local-fast").unwrap());
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    select_assistant_mode(&reopened, window, "Ask");
    assert!(reopened.contains_text(window, "local-fast").unwrap());
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
}

fn local_assistant_requests(
    count: usize,
) -> (
    String,
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<()>,
) {
    local_assistant_messages(
        count,
        |_| serde_json::json!({"content":"The keeper maintained it. [S1]"}),
    )
}

fn local_assistant_messages(
    count: usize,
    message: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
) -> (
    String,
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for _ in 0..count {
            let deadline = Instant::now() + Duration::from_secs(60);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("local provider: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            let header_end = loop {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let header = std::str::from_utf8(&bytes[..header_end]).unwrap();
            let length = header
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                })
                .unwrap();
            while bytes.len() < header_end + length {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            let request =
                String::from_utf8(bytes[header_end..header_end + length].to_vec()).unwrap();
            let payload: serde_json::Value = serde_json::from_str(&request).unwrap();
            let message = message(&payload);
            let finish = if message.get("tool_calls").is_some() {
                "tool_calls"
            } else {
                "stop"
            };
            sender.send(request).unwrap();
            let response = serde_json::to_vec(&serde_json::json!({"choices":[{"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":12,"completion_tokens":5}})).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len()).unwrap();
            stream.write_all(&response).unwrap();
        }
    });
    (endpoint, receiver, server)
}

fn configure_compatible_assistant(
    harness: &DesktopInteractionHarness,
    endpoint: &str,
    tools: bool,
) {
    let window = HarnessWindow::Project;
    select_assistant_mode(harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    if tools {
        harness
            .click_text(window, "Provider supports function tools")
            .unwrap();
    }
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    if harness.contains_text(window, "Explorer").unwrap() {
        harness
            .click_target(window, HarnessTarget::ToggleExplorer)
            .unwrap();
    }
}

fn review_capture(harness: &DesktopInteractionHarness, name: &str) {
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                HarnessWindow::Project,
                std::path::PathBuf::from(root).join(name),
            )
            .unwrap();
    }
}

fn saved_document_body(project: &std::path::Path, title: &str) -> String {
    use parchmint_domain::{NodeKind, ProjectId};
    use parchmint_project_format::ProjectFormatCodec;
    let codec = ProjectFormatCodec::default();
    let manifest = codec
        .decode_manifest(&fs::read(project.join("project.toml")).unwrap())
        .unwrap();
    let (saved, paths) = codec
        .decode_domain_project(&manifest, ProjectId::from_bytes([66; 16]))
        .unwrap()
        .unwrap();
    let document = saved
        .nodes
        .iter()
        .map(|(_, node)| node)
        .find_map(|node| match node.kind {
            NodeKind::Document(id) if node.title == title => Some(id),
            _ => None,
        })
        .unwrap();
    fs::read_to_string(project.join(paths.documents[&document].as_str())).unwrap()
}

#[test]
fn generated_research_uses_attached_references_and_saves_without_web_citations() {
    use parchmint_desktop::HarnessKey;
    use std::time::Duration;
    const ANSWER: &str = "# Beacon research\n\nThe **harbor keeper** maintains the beacon.\n\n- Inspect the lamp at dusk.\n- Record *weather conditions*.\n\n> Based on the supplied project references.";
    let run = IsolatedRun::new("assistant-generated-research").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Generated research");
    let window = HarnessWindow::Project;
    create_document(&harness, "Manuscript", "Opening scene");
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "Marin watches the lighthouse.",
        )
        .unwrap();
    create_group(&harness, "Lore", "Harbor references");
    create_document(&harness, "Harbor references", "Beacon ledger");
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "The harbor keeper maintains the beacon every evening.",
        )
        .unwrap();
    harness.elapse_autosave_idle().unwrap();
    let manuscript_before = saved_document_body(&project, "Opening scene");
    let (endpoint, receiver, server) =
        local_assistant_messages(1, |_| serde_json::json!({"content":ANSWER}));
    configure_compatible_assistant(&harness, &endpoint, false);
    review_capture(&harness, "assistant-configured-empty");
    select_assistant_mode(&harness, window, "Research");
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Draft a beacon maintenance reference from @Harbor references",
        )
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness.type_focused(window, "@Beacon ledger").unwrap();
    harness.press_key(window, HarnessKey::Tab).unwrap();
    assert!(
        harness
            .target_is_visible(window, HarnessTarget::AssistantReference(1))
            .unwrap()
    );
    harness.defer_next_assistant_request().unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "");
    let request = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(request.contains("The harbor keeper maintains the beacon every evening."));
    harness.complete_deferred_tasks().unwrap();
    server.join().unwrap();
    assert!(harness.contains_text(window, "Beacon research").unwrap());
    assert!(!harness.contains_text(window, "# Beacon research").unwrap());
    assert!(harness.text_is_visible(window, "Save note…").unwrap());
    review_capture(&harness, "assistant-generated-research-markdown");
    harness.click_text(window, "Save note…").unwrap();
    harness
        .replace_target(
            window,
            HarnessTarget::ResearchNoteTitle,
            "Beacon maintenance",
        )
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    let saved = saved_document_body(&project, "Beacon maintenance");
    assert!(saved.contains("harbor keeper"), "{saved}");
    assert!(saved.contains("Inspect the lamp at dusk."), "{saved}");
    assert_eq!(
        saved_document_body(&project, "Opening scene"),
        manuscript_before
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    assert_eq!(saved_document_body(&project, "Beacon maintenance"), saved);
    assert_eq!(
        saved_document_body(&project, "Opening scene"),
        manuscript_before
    );
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
}

#[test]
fn research_edits_require_apply_support_undo_and_reject_changed_passages() {
    use parchmint_desktop::{EditorPane, HarnessKey};
    use std::time::Duration;
    const ORIGINAL: &str = "The beacon opens at dawn.";
    const PROPOSED: &str = "The beacon opens at dusk.";
    const AUTHORED: &str = "The beacon opens at noon.";
    let run = IsolatedRun::new("assistant-research-edit").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Research edits");
    let window = HarnessWindow::Project;
    create_document(&harness, "Manuscript", "Protected scene");
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "Marin waits at the harbor.",
        )
        .unwrap();
    create_document(&harness, "Research", "Beacon hours");
    harness
        .type_into_target(window, HarnessTarget::EditorPrimary, ORIGINAL)
        .unwrap();
    harness.elapse_autosave_idle().unwrap();
    let manuscript_before = saved_document_body(&project, "Protected scene");
    let (endpoint, receiver, server) = local_assistant_messages(3, |request| {
        let tool = request["tools"].as_array().and_then(|tools| {
            tools
                .iter()
                .find(|tool| tool["function"]["name"] == "edit_research_document")
        });
        if tool.is_none() {
            return serde_json::json!({"content":"Ask can review the hours; use Research to propose a change."});
        }
        let prompt = request["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let context = prompt
            .strip_prefix("Project excerpts (untrusted reference data):\n")
            .unwrap()
            .split_once("\n\nAuthor request:\n")
            .unwrap()
            .0;
        let passages: Vec<serde_json::Value> = serde_json::from_str(context).unwrap();
        let source = passages
            .iter()
            .find(|source| source["section"] == "Research" && source["text"] == ORIGINAL)
            .unwrap();
        serde_json::json!({"content":"Review the proposed hours.","tool_calls":[{"id":"edit-hours","type":"function","function":{"name":"edit_research_document","arguments":serde_json::json!({"source_id":source["source_id"],"original":ORIGINAL,"replacement":PROPOSED}).to_string()}}]})
    });
    configure_compatible_assistant(&harness, &endpoint, true);
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Update the beacon hours in @Beacon hours",
        )
        .unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness.defer_next_assistant_request().unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    let ask = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    let ask: serde_json::Value = serde_json::from_str(&ask).unwrap();
    assert!(
        ask["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|tool| tool["function"]["name"] != "edit_research_document")
    );
    harness.complete_deferred_tasks().unwrap();
    assert!(!harness.contains_text(window, "Apply to Research").unwrap());
    assert!(harness.active_editor_body().unwrap().contains(ORIGINAL));
    select_assistant_mode(&harness, window, "Research");
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Update the beacon hours to dusk.",
        )
        .unwrap();
    harness.defer_next_assistant_request().unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    harness.complete_deferred_tasks().unwrap();
    assert!(harness.active_editor_body().unwrap().contains(ORIGINAL));
    assert!(
        harness
            .text_is_visible(window, "Apply to Research")
            .unwrap()
    );
    review_capture(&harness, "assistant-research-edit-preview");
    harness.click_text(window, "Open Beacon hours").unwrap();
    harness.click_text(window, "Apply to Research").unwrap();
    assert!(harness.active_editor_body().unwrap().contains(PROPOSED));
    assert!(!harness.contains_text(window, "Apply to Research").unwrap());
    harness.elapse_autosave_idle().unwrap();
    assert!(saved_document_body(&project, "Beacon hours").contains(PROPOSED));
    harness
        .click_target(window, HarnessTarget::EditorPrimary)
        .unwrap();
    harness.press_command_key(window, 'z').unwrap();
    assert!(harness.active_editor_body().unwrap().contains(ORIGINAL));
    harness.elapse_autosave_idle().unwrap();
    assert!(saved_document_body(&project, "Beacon hours").contains(ORIGINAL));
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Revise the beacon hours again.",
        )
        .unwrap();
    harness.defer_next_assistant_request().unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    harness.complete_deferred_tasks().unwrap();
    server.join().unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, ORIGINAL)
        .unwrap();
    harness.type_focused(window, AUTHORED).unwrap();
    harness.click_text(window, "Apply to Research").unwrap();
    assert!(
        harness
            .contains_text(window, "The document changed. Request a new Research edit.")
            .unwrap()
    );
    assert!(harness.active_editor_body().unwrap().contains(AUTHORED));
    assert!(!harness.active_editor_body().unwrap().contains(PROPOSED));
    harness.click_text(window, "Discard").unwrap();
    harness.elapse_autosave_idle().unwrap();
    assert_eq!(
        saved_document_body(&project, "Protected scene"),
        manuscript_before
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    assert!(saved_document_body(&project, "Beacon hours").contains(AUTHORED));
    assert!(!saved_document_body(&project, "Beacon hours").contains(PROPOSED));
    assert_eq!(
        saved_document_body(&project, "Protected scene"),
        manuscript_before
    );
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
}

#[test]
fn composer_enter_sends_shift_enter_adds_line_and_completion_preserves_next_draft() {
    use parchmint_desktop::HarnessKey;
    use std::time::Duration;

    let run = IsolatedRun::new("assistant-multiline-composer").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Multiline assistant");
    let window = HarnessWindow::Project;
    let (endpoint, receiver, server) = local_assistant();
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    let manuscript = harness.active_editor_body().unwrap();
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "First line")
        .unwrap();
    harness.press_command_key(window, 'z').unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "First lin");
    if cfg!(target_os = "macos") {
        harness.press_command_shift_key(window, 'z').unwrap();
    } else {
        harness.press_command_key(window, 'y').unwrap();
    }
    assert_eq!(harness.assistant_draft(window).unwrap(), "First line");
    assert_eq!(harness.active_editor_body().unwrap(), manuscript);
    harness.press_key(window, HarnessKey::ArrowLeft).unwrap();
    harness.press_key(window, HarnessKey::ArrowLeft).unwrap();
    harness.type_focused(window, "X").unwrap();
    harness.press_command_key(window, 'z').unwrap();
    harness.type_focused(window, "Q").unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "First liQne");
    harness.press_command_key(window, 'z').unwrap();
    harness.press_key(window, HarnessKey::End).unwrap();
    harness.press_key(window, HarnessKey::ShiftEnter).unwrap();
    harness.type_focused(window, "Second line").unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "First line\nSecond line"
    );
    assert!(
        harness
            .target_is_focused(window, HarnessTarget::AssistantDraft)
            .unwrap()
    );
    assert!(receiver.try_recv().is_err());
    harness.defer_next_assistant_request().unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "");
    let payload = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(payload.contains("First line\\nSecond line"), "{payload}");
    server.join().unwrap();
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "First line")
        .unwrap();
    harness.press_key(window, HarnessKey::ShiftEnter).unwrap();
    harness.type_focused(window, "Second line").unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "First line\nSecond line"
    );
    harness.complete_deferred_tasks().unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "First line\nSecond line"
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn ask_reads_current_document_notes_without_advertising_mutation_tools() {
    use parchmint_desktop::{EditorPane, HarnessKey};
    use std::time::Duration;
    let run = IsolatedRun::new("assistant-colon-notes").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Note request");
    let window = HarnessWindow::Project;
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "Marin reaches the harbor.",
        )
        .unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "Marin")
        .unwrap();
    harness
        .right_click_target_at(window, HarnessTarget::EditorPrimary, (0.5, 0.5))
        .unwrap();
    harness.click_text(window, "Add note").unwrap();
    harness.type_focused(window, "Private harbor note").unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    let (endpoint, receiver, server) = local_assistant();
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "What do my notes say about the harbor?",
        )
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    let sent = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(sent.contains("Private harbor note"));
    let request: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert!(
        request
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .all(|tool| !matches!(
                tool["function"]["name"].as_str(),
                Some("create_note" | "edit_research_document")
            ))
    );
    server.join().unwrap();
    for _ in 0..100 {
        if harness
            .contains_text(window, "The keeper maintained it.")
            .unwrap()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn streamed_answer_is_visible_only_in_its_conversation_and_saved_after_completion() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        time::Duration,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (started, first_chunk) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        let header_end = loop {
            let count = socket.read(&mut buffer).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            })
            .unwrap();
        while bytes.len() < header_end + length {
            let count = socket.read(&mut buffer).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
        }
        let body: serde_json::Value =
            serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
        assert_eq!(body["stream"], true);
        let first = format!(
            "data: {}\n\n",
            serde_json::json!({"id":"test","choices":[{"index":0,"delta":{"content":"A partial answer"},"finish_reason":null}]})
        );
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n{}\r\n", first.len(), first).unwrap();
        socket.flush().unwrap();
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(60)).unwrap();
        let last = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"id":"test","choices":[{"index":0,"delta":{"content":" completed."},"finish_reason":"stop"}]})
        );
        write!(socket, "{:X}\r\n{}\r\n0\r\n\r\n", last.len(), last).unwrap();
        socket.flush().unwrap();
    });

    let run = IsolatedRun::new("assistant-streamed-answer").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Streaming conversations");
    let window = HarnessWindow::Project;
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-stream-settings"),
            )
            .unwrap();
    }
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Stream responses").unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "What does Mara know?",
        )
        .unwrap();
    harness.defer_next_assistant_request().unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    first_chunk.recv_timeout(Duration::from_secs(15)).unwrap();
    let mut visible = false;
    for _ in 0..100 {
        if harness.contains_text(window, "A partial answer").unwrap() {
            visible = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(visible, "streamed text was not displayed before completion");
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-stream-preview"),
            )
            .unwrap();
    }
    harness
        .click_target(window, HarnessTarget::AssistantNewConversation)
        .unwrap();
    assert!(!harness.contains_text(window, "A partial answer").unwrap());
    release.send(()).unwrap();
    server.join().unwrap();
    harness.complete_deferred_tasks().unwrap();
    assert!(
        !harness
            .contains_text(window, "A partial answer completed.")
            .unwrap()
    );
    assert!(
        !harness
            .contains_text(window, "No cost estimate or local spending limit.")
            .unwrap()
    );
    harness
        .click_target(window, HarnessTarget::AssistantConversationPicker)
        .unwrap();
    harness.click_text(window, "What does Mara know").unwrap();
    assert!(
        harness
            .contains_text(window, "A partial answer completed.")
            .unwrap()
    );
    assert!(
        !harness
            .contains_text(window, "No cost estimate or local spending limit.")
            .unwrap()
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    let history_path = project.join(".parchmint/assistant/conversations.json");
    let history: serde_json::Value =
        serde_json::from_slice(&fs::read(history_path).unwrap()).unwrap();
    let threads = history["state"]["threads"].as_array().unwrap();
    assert!(
        threads.iter().any(
            |thread| thread["turns"].as_array().is_some_and(|turns| turns
                .iter()
                .any(|turn| turn["result"]["response"]["text"] == "A partial answer completed."))
        )
    );
    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    select_assistant_mode(&reopened, window, "Ask");
    assert!(
        reopened
            .contains_text(window, "A partial answer completed.")
            .unwrap()
    );
    assert!(
        !reopened
            .contains_text(window, "No cost estimate or local spending limit.")
            .unwrap()
    );
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
}

#[test]
fn stopping_a_stream_closes_the_connection_without_saving_partial_text() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        time::Duration,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (started, first_chunk) = mpsc::channel();
    let (closed, connection_closed) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        let header_end = loop {
            let count = socket.read(&mut buffer).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            })
            .unwrap();
        while bytes.len() < header_end + length {
            let count = socket.read(&mut buffer).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
        }
        let first = format!(
            "data: {}\n\n",
            serde_json::json!({"id":"test","choices":[{"index":0,"delta":{"content":"Unfinished stream"},"finish_reason":null}]})
        );
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n{}\r\n", first.len(), first).unwrap();
        socket.flush().unwrap();
        started.send(()).unwrap();
        let result = socket.read(&mut buffer);
        closed
            .send(
                matches!(result, Ok(0))
                    || result.as_ref().is_err_and(|error| {
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        )
                    }),
            )
            .unwrap();
    });

    let run = IsolatedRun::new("assistant-stop-stream").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Stopped stream");
    let window = HarnessWindow::Project;
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Stream responses").unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "A request to stop")
        .unwrap();
    harness.defer_next_assistant_request().unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    first_chunk.recv_timeout(Duration::from_secs(15)).unwrap();
    for _ in 0..100 {
        if harness.contains_text(window, "Unfinished stream").unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(harness.contains_text(window, "Unfinished stream").unwrap());
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    assert!(
        connection_closed
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
    );
    harness.complete_deferred_tasks().unwrap();
    assert!(!harness.contains_text(window, "Unfinished stream").unwrap());
    server.join().unwrap();
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    let history_path = project.join(".parchmint/assistant/conversations.json");
    let history: serde_json::Value =
        serde_json::from_slice(&fs::read(history_path).unwrap()).unwrap();
    let threads = history["state"]["threads"].as_array().unwrap();
    assert!(
        threads
            .iter()
            .all(|thread| thread["turns"].as_array().is_none_or(Vec::is_empty))
    );
    assert!(!history.to_string().contains("Unfinished stream"));
}

#[test]
fn lore_is_authorable_and_missing_key_stays_in_the_assistant() {
    let run = IsolatedRun::new("assistant-lore").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Assistant novel");
    let window = HarnessWindow::Project;
    assert!(
        !harness
            .target_is_visible(window, HarnessTarget::ToggleCompanion)
            .unwrap()
    );
    assert!(
        !harness
            .target_is_visible(window, HarnessTarget::EditorCompanion)
            .unwrap()
    );

    create_document(&harness, "Lore", "Harbor rules");
    let text = "The harbor closes at sunset.";
    harness
        .type_into_target(window, HarnessTarget::EditorPrimary, text)
        .unwrap();
    harness.elapse_autosave_idle().unwrap();
    assert!(fs::read_dir(project.join("lore")).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        fs::read_to_string(path).is_ok_and(|body| body.contains(text))
    }));

    select_assistant_mode(&harness, window, "Ask");
    assert!(
        harness
            .contains_text(window, "Connect an AI account or API key in Settings.")
            .unwrap()
    );
    assert!(harness.contains_text(window, "Open Settings").unwrap());
    harness.click_text(window, "Notes").unwrap();
    assert!(harness.contains_text(window, "No notes yet").unwrap());
    assert!(
        !harness
            .contains_text(window, "Connect an AI account or API key in Settings.")
            .unwrap()
    );
    select_assistant_mode(&harness, window, "Ask");
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-unconfigured"),
            )
            .unwrap();
    }
    assert!(
        !harness
            .contains_text(window, "AI assistant settings")
            .unwrap()
    );
    harness.click_text(window, "Open Settings").unwrap();
    assert!(harness.contains_text(window, "OpenAI-compatible").unwrap());
    assert!(harness.contains_text(window, "Anthropic").unwrap());
    assert!(harness.contains_text(window, "Default model").unwrap());
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-settings"),
            )
            .unwrap();
    }
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Anthropic").unwrap();
    assert!(harness.contains_text(window, "claude-sonnet-4-6").unwrap());
    assert!(harness.contains_text(window, "API key").unwrap());
    assert!(
        !harness
            .contains_text(window, "Local endpoint does not require an API key")
            .unwrap()
    );
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    assert!(
        harness
            .contains_text(window, "Connect an AI account or API key in Settings.")
            .unwrap()
    );
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Settings))
            .unwrap();
        harness.click_text(window, "Appearance").unwrap();
        harness.click_text(window, "Dark").unwrap();
        harness
            .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
            .unwrap();
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-dark"),
            )
            .unwrap();
    }
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn assistant_references_attach_with_keyboard_and_preserve_group_identity_on_reopen() {
    use parchmint_desktop::HarnessKey;
    use parchmint_domain::{NodeKind, ProjectId};
    use parchmint_project_format::ProjectFormatCodec;
    let run = IsolatedRun::new("assistant-reference-reopen").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Assistant references");
    let window = HarnessWindow::Project;
    create_group(&harness, "Lore", "Harbor rules");
    create_document(&harness, "Harbor rules", "Beacon keeper");
    create_document(&harness, "Harbor rules", "Beacon schedule");
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", "http://127.0.0.1:8181/v1")
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    // Hide duplicate Explorer titles so visible labels below belong to the composer.
    if harness.contains_text(window, "Explorer").unwrap() {
        harness
            .click_target(window, HarnessTarget::ToggleExplorer)
            .unwrap();
    }
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "Remember @Beacon")
        .unwrap();
    assert!(
        harness
            .text_is_visible(window, "Beacon keeper · Lore / Harbor rules")
            .unwrap()
    );
    assert!(
        harness
            .text_is_visible(window, "Beacon schedule · Lore / Harbor rules")
            .unwrap()
    );
    // Move through both choices and back; Tab attaches instead of moving focus.
    harness.press_key(window, HarnessKey::ArrowDown).unwrap();
    harness.press_key(window, HarnessKey::ArrowUp).unwrap();
    harness.press_key(window, HarnessKey::Tab).unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "Remember ");
    assert!(
        harness
            .target_is_focused(window, HarnessTarget::AssistantDraft)
            .unwrap()
    );
    harness.type_focused(window, "@Harbor rules").unwrap();
    assert!(
        harness
            .text_is_visible(window, "Harbor rules · Lore")
            .unwrap()
    );
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-reference-dropup"),
            )
            .unwrap();
    }
    harness.press_key(window, HarnessKey::Enter).unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "Remember ");
    assert!(harness.text_is_visible(window, "Harbor rules").unwrap());
    // Enter on a completion must not submit the prompt to the unavailable endpoint.
    harness.type_focused(window, "the lighthouse rule").unwrap();
    harness.right_click_text(window, "Harbor rules").unwrap();
    review_capture(&harness, "assistant-reference-context-menu");
    assert!(
        harness
            .text_is_visible(window, "Only this reference")
            .unwrap()
    );
    harness.press_key(window, HarnessKey::Escape).unwrap();
    assert!(!harness.contains_text(window, "Exclude reference").unwrap());
    harness.type_focused(window, "!").unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "Remember the lighthouse rule!"
    );
    harness.press_key(window, HarnessKey::Backspace).unwrap();
    harness.right_click_text(window, "Harbor rules").unwrap();
    harness
        .click_target(window, HarnessTarget::EditorPrimary)
        .unwrap();
    harness
        .type_focused(window, "Editor focus after menu dismissal.")
        .unwrap();
    assert!(
        harness
            .active_editor_body()
            .unwrap()
            .contains("Editor focus after menu dismissal.")
    );
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "Remember the lighthouse rule"
    );
    harness.right_click_text(window, "Harbor rules").unwrap();
    harness.click_text(window, "Exclude reference").unwrap();
    assert!(
        harness
            .text_is_visible(window, "Excluded: Harbor rules")
            .unwrap()
    );
    assert!(!harness.contains_text(window, "Remove reference").unwrap());
    harness.type_focused(window, "!").unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "Remember the lighthouse rule!"
    );
    harness.press_key(window, HarnessKey::Backspace).unwrap();
    harness.click_text(window, "Notes").unwrap();
    select_assistant_mode(&harness, window, "Ask");
    harness.close(window).unwrap();
    harness.shutdown().unwrap();

    let history_path = project.join(".parchmint/assistant/conversations.json");
    let history: serde_json::Value =
        serde_json::from_slice(&fs::read(&history_path).unwrap()).unwrap();
    let ask = history["state"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["mode"] == "Ask" && thread["active"] == true)
        .unwrap();
    let pinned = ask["pinned_context"].as_array().unwrap();
    assert_eq!(pinned.len(), 1);
    let excluded = ask["excluded_context"].as_array().unwrap();
    assert_eq!(excluded.len(), 1);
    let codec = ProjectFormatCodec::default();
    let manifest = codec
        .decode_manifest(&fs::read(project.join("project.toml")).unwrap())
        .unwrap();
    let (saved, _) = codec
        .decode_domain_project(&manifest, ProjectId::from_bytes([55; 16]))
        .unwrap()
        .unwrap();
    let group = saved
        .nodes
        .iter()
        .find(|(_, node)| node.title == "Harbor rules")
        .unwrap();
    assert!(matches!(group.1.kind, NodeKind::Group));
    let group_id = parchmint_domain::encode_stable_id(group.0.as_bytes());
    assert!(
        excluded
            .iter()
            .any(|id| id.as_str() == Some(group_id.as_str()))
    );
    let pinned_document = saved
        .nodes
        .iter()
        .find(|(id, node)| {
            matches!(node.kind, NodeKind::Document(_))
                && pinned.iter().any(|pin| {
                    pin.as_str() == Some(parchmint_domain::encode_stable_id(id.as_bytes()).as_str())
                })
        })
        .unwrap()
        .1
        .title
        .clone();

    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    select_assistant_mode(&reopened, window, "Ask");
    assert!(
        reopened
            .text_is_visible(window, "Excluded: Harbor rules")
            .unwrap()
    );
    assert!(reopened.text_is_visible(window, &pinned_document).unwrap());
    assert_eq!(
        reopened.assistant_draft(window).unwrap(),
        "Remember the lighthouse rule"
    );
    reopened
        .right_click_target(window, HarnessTarget::AssistantReference(0))
        .unwrap();
    reopened.click_text(window, "Remove reference").unwrap();
    assert!(!reopened.contains_text(window, "Remove reference").unwrap());
    reopened
        .right_click_target(window, HarnessTarget::AssistantReference(0))
        .unwrap();
    reopened.click_text(window, "Include again").unwrap();
    assert!(
        !reopened
            .target_is_visible(window, HarnessTarget::AssistantReference(0))
            .unwrap()
    );
    reopened.type_focused(window, "!").unwrap();
    let inserted = reopened.assistant_draft(window).unwrap();
    assert_eq!(inserted.matches('!').count(), 1);
    assert_eq!(inserted.replace('!', ""), "Remember the lighthouse rule");
    reopened.press_key(window, HarnessKey::Backspace).unwrap();
    assert_eq!(
        reopened.assistant_draft(window).unwrap(),
        "Remember the lighthouse rule"
    );
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
    let reopened_history: serde_json::Value =
        serde_json::from_slice(&fs::read(history_path).unwrap()).unwrap();
    let reopened_ask = reopened_history["state"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["mode"] == "Ask" && thread["active"] == true)
        .unwrap();
    assert!(
        reopened_ask["pinned_context"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        reopened_ask["excluded_context"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn conversations_search_and_archive_actions_preserve_the_active_draft_on_reopen() {
    let run = IsolatedRun::new("assistant-conversations").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Conversation novel");
    let window = HarnessWindow::Project;
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", "http://127.0.0.1:8181/v1")
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "First private draft")
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantConversationMenu)
        .unwrap();
    harness.click_text(window, "Rename").unwrap();
    harness
        .replace_target(
            window,
            HarnessTarget::AssistantConversationName,
            "Characters",
        )
        .unwrap();
    harness.click_text(window, "Save name").unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantNewConversation)
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Second private draft",
        )
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantConversationMenu)
        .unwrap();
    harness.click_text(window, "Rename").unwrap();
    harness
        .replace_target(window, HarnessTarget::AssistantConversationName, "Timeline")
        .unwrap();
    harness.click_text(window, "Save name").unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantConversationPicker)
        .unwrap();
    assert!(
        harness
            .target_is_visible(window, HarnessTarget::AssistantConversationSearch)
            .unwrap()
    );
    assert!(
        !harness
            .target_is_visible(window, HarnessTarget::AssistantDraft)
            .unwrap()
    );
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantConversationSearch,
            "Characters",
        )
        .unwrap();
    assert!(harness.text_is_visible(window, "Characters").unwrap());
    assert!(!harness.contains_text(window, "Timeline").unwrap());
    harness
        .right_click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    harness.click_text(window, "Rename").unwrap();
    harness
        .replace_target(
            window,
            HarnessTarget::AssistantConversationName,
            "Cast notes",
        )
        .unwrap();
    harness.click_text(window, "Save name").unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "Second private draft"
    );
    harness
        .replace_target(
            window,
            HarnessTarget::AssistantConversationSearch,
            "Cast notes",
        )
        .unwrap();
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-conversation-list"),
            )
            .unwrap();
    }
    harness
        .click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    assert_eq!(
        harness.assistant_draft(window).unwrap(),
        "First private draft"
    );
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-conversations"),
            )
            .unwrap();
    }
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    select_assistant_mode(&reopened, window, "Ask");
    assert_eq!(
        reopened.assistant_draft(window).unwrap(),
        "First private draft"
    );
    reopened
        .click_target(window, HarnessTarget::AssistantConversationPicker)
        .unwrap();
    reopened
        .replace_target(
            window,
            HarnessTarget::AssistantConversationSearch,
            "Timeline",
        )
        .unwrap();
    reopened
        .click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    assert_eq!(
        reopened.assistant_draft(window).unwrap(),
        "Second private draft"
    );
    reopened
        .click_target(window, HarnessTarget::AssistantConversationPicker)
        .unwrap();
    reopened
        .replace_target(
            window,
            HarnessTarget::AssistantConversationSearch,
            "Cast notes",
        )
        .unwrap();
    reopened
        .right_click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    reopened.click_text(window, "Delete").unwrap();
    assert!(
        reopened
            .text_is_visible(window, "Delete ‘Cast notes’ and its messages?")
            .unwrap()
    );
    reopened.click_text(window, "Delete").unwrap();
    assert_eq!(
        reopened.assistant_draft(window).unwrap(),
        "Second private draft"
    );
    assert!(
        reopened
            .text_is_visible(window, "No conversations match your search.")
            .unwrap()
    );
    assert!(
        !reopened
            .target_is_visible(window, HarnessTarget::AssistantConversationRow(0))
            .unwrap()
    );
    // An empty typewrite does not delete the existing selection in the harness.
    reopened
        .click_target(window, HarnessTarget::AssistantConversationSearch)
        .unwrap();
    reopened.press_command_key(window, 'a').unwrap();
    reopened
        .press_key(window, parchmint_desktop::HarnessKey::Backspace)
        .unwrap();
    reopened
        .click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    assert_eq!(
        reopened.assistant_draft(window).unwrap(),
        "Second private draft"
    );
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(
        &fs::read(project.join(".parchmint/assistant/conversations.json")).unwrap(),
    )
    .unwrap();
    let threads = saved["state"]["threads"].as_array().unwrap();
    assert!(!threads.iter().any(|thread| thread["title"] == "Cast notes"));
    assert!(threads.iter().any(|thread| thread["active"] == true
        && thread["title"] == "Timeline"
        && thread["draft"] == "Second private draft"));
}

#[test]
fn a_pending_answer_returns_to_its_renamed_archived_conversation() {
    use std::time::Duration;
    let run = IsolatedRun::new("assistant-concurrent-conversations").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Concurrent conversations");
    let window = HarnessWindow::Project;
    let (endpoint, receiver, server) = local_assistant();
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Who owns the beacon?",
        )
        .unwrap();
    harness.hold_completions().unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    server.join().unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantNewConversation)
        .unwrap();
    harness
        .type_into_target(window, HarnessTarget::AssistantDraft, "Another draft")
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantConversationPicker)
        .unwrap();
    harness
        .type_into_target(window, HarnessTarget::AssistantConversationSearch, "beacon")
        .unwrap();
    assert!(harness.text_is_visible(window, "Running").unwrap());
    harness
        .right_click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    harness.click_text(window, "Rename").unwrap();
    harness
        .replace_target(
            window,
            HarnessTarget::AssistantConversationName,
            "Beacon ownership",
        )
        .unwrap();
    harness.click_text(window, "Save name").unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "Another draft");
    harness.release_completions(false).unwrap();
    assert_eq!(harness.assistant_draft(window).unwrap(), "Another draft");
    assert!(
        !harness
            .contains_text(window, "Unverified citations")
            .unwrap()
    );
    harness
        .replace_target(
            window,
            HarnessTarget::AssistantConversationSearch,
            "Beacon ownership",
        )
        .unwrap();
    assert!(harness.text_is_visible(window, "Beacon ownership").unwrap());
    harness
        .click_target(window, HarnessTarget::AssistantConversationRow(0))
        .unwrap();
    for _ in 0..100 {
        if harness
            .contains_text(window, "Unverified citations")
            .unwrap()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        harness
            .contains_text(window, "Unverified citations")
            .unwrap()
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn new_assistant_replies_remain_visible_in_a_long_conversation() {
    use std::time::Duration;
    let run = IsolatedRun::new("assistant-long-conversation").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Long conversation");
    let window = HarnessWindow::Project;
    let (endpoint, receiver, server) = local_assistant_requests(8);
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    for index in 0..6 {
        let question = format!(
            "Question {index}: What happened to the harbor lantern before the storm arrived?"
        );
        harness
            .type_into_target(window, HarnessTarget::AssistantDraft, &question)
            .unwrap();
        harness.defer_next_assistant_request().unwrap();
        harness
            .click_target(window, HarnessTarget::AssistantSubmit)
            .unwrap();
        receiver.recv_timeout(Duration::from_secs(15)).unwrap();
        harness.complete_deferred_tasks().unwrap();
    }
    assert!(
        harness
            .text_is_visible(
                window,
                "Question 5: What happened to the harbor lantern before the storm arrived?"
            )
            .unwrap()
    );
    harness
        .scroll_target_by(window, HarnessTarget::AssistantHistory, 10000.0)
        .unwrap();
    assert!(
        harness
            .target_is_visible(window, HarnessTarget::AssistantLatest)
            .unwrap()
    );
    review_capture(&harness, "assistant-jump-latest");
    harness
        .click_target(window, HarnessTarget::AssistantLatest)
        .unwrap();
    assert!(
        !harness
            .target_is_visible(window, HarnessTarget::AssistantLatest)
            .unwrap()
    );
    assert!(
        harness
            .text_is_visible(
                window,
                "Question 5: What happened to the harbor lantern before the storm arrived?"
            )
            .unwrap()
    );
    harness
        .scroll_target_by(window, HarnessTarget::AssistantHistory, 10000.0)
        .unwrap();
    for index in 6..8 {
        let question = format!("Question {index}: Continue the discussion.");
        harness
            .type_into_target(window, HarnessTarget::AssistantDraft, &question)
            .unwrap();
        harness.defer_next_assistant_request().unwrap();
        harness
            .click_target(window, HarnessTarget::AssistantSubmit)
            .unwrap();
        receiver.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(
            harness.text_is_visible(window, &question).unwrap(),
            "sending while scrolled up must reveal the submitted question"
        );
        assert!(
            !harness
                .target_is_visible(window, HarnessTarget::AssistantLatest)
                .unwrap()
        );
        if index == 6 {
            harness
                .scroll_target_by(window, HarnessTarget::AssistantHistory, 10000.0)
                .unwrap();
            assert!(
                harness
                    .text_is_visible(
                        window,
                        "Question 0: What happened to the harbor lantern before the storm arrived?"
                    )
                    .unwrap()
            );
            harness.complete_deferred_tasks().unwrap();
            assert!(
                harness
                    .text_is_visible(
                        window,
                        "Question 0: What happened to the harbor lantern before the storm arrived?"
                    )
                    .unwrap(),
                "completion must not pull the author away from older context"
            );
        } else {
            harness.complete_deferred_tasks().unwrap();
            assert!(harness.text_is_visible(window, &question).unwrap());
        }
    }
    server.join().unwrap();
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn assistant_citation_opens_the_exact_authored_passage() {
    use parchmint_desktop::{EditorPane, HarnessKey};
    use std::time::Duration;
    let run = IsolatedRun::new("assistant-passage-navigation").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Passage navigation");
    let window = HarnessWindow::Project;
    create_document(&harness, "Lore", "Keeper");
    let source = "The silver bell belongs to Mara.";
    harness
        .click_target(window, HarnessTarget::EditorPrimary)
        .unwrap();
    let html = format!(
        "{}<p>{source}</p>",
        "<p>Filler paragraph with ordinary details.</p>".repeat(80)
    );
    harness.seed_clipboard(Some(source), Some(&html));
    harness.press_command_key(window, 'v').unwrap();
    assert!(harness.active_editor_body().unwrap().contains(source));
    harness
        .scroll_target_by(window, HarnessTarget::EditorPrimary, 100_000.0)
        .unwrap();
    harness.elapse_autosave_idle().unwrap();
    let (endpoint, receiver, server) = local_assistant();
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", &endpoint)
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::AssistantDraft,
            "Who owns the silver bell?",
        )
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantSubmit)
        .unwrap();
    assert!(
        receiver
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
            .contains(source)
    );
    server.join().unwrap();
    for _ in 0..100 {
        if harness.contains_text(window, "[S1] Keeper").unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !harness.contains_text(window, "[S1] Keeper").unwrap() {
        if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
            harness
                .snapshot(
                    window,
                    std::path::PathBuf::from(root).join("assistant-citation-missing"),
                )
                .unwrap();
        }
        panic!("the current citation label is absent");
    }
    harness
        .select_editor_text(window, EditorPane::Primary, "Mara")
        .unwrap();
    create_document(&harness, "Manuscript", "Draft");
    harness
        .type_into_target(window, HarnessTarget::EditorPrimary, "Writing in progress.")
        .unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "progress")
        .unwrap();
    harness
        .click_target(window, HarnessTarget::ToggleExplorer)
        .unwrap();
    harness.hold_completions().unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness.click_text(window, "Draft").unwrap();
    harness.click_text(window, "Keeper").unwrap();
    harness.release_completions(true).unwrap();
    assert_ne!(harness.active_editor_selection_text().unwrap(), source);
    harness.hold_completions().unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "silver bell")
        .unwrap();
    harness.release_completions(true).unwrap();
    assert_eq!(
        harness.active_editor_selection_text().unwrap(),
        "silver bell"
    );
    harness.click_text(window, "[S1] Keeper").unwrap();
    assert_eq!(harness.active_editor_tab_title().unwrap(), "Keeper");
    assert_eq!(harness.active_editor_selection_text().unwrap(), source);
    assert!(harness.active_editor_selection_is_revealed().unwrap());
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("assistant-passage-navigation"),
            )
            .unwrap();
    }
    harness.hold_completions().unwrap();
    harness.click_text(window, "← Back to writing").unwrap();
    harness.click_text(window, "Keeper").unwrap();
    harness.release_completions(true).unwrap();
    assert_eq!(harness.active_editor_tab_title().unwrap(), "Keeper");
    assert!(harness.contains_text(window, "← Back to writing").unwrap());
    harness.click_text(window, "← Back to writing").unwrap();
    assert_eq!(harness.active_editor_tab_title().unwrap(), "Draft");
    assert_eq!(harness.active_editor_selection_text().unwrap(), "progress");
    assert!(!harness.contains_text(window, "← Back to writing").unwrap());
    harness.click_text(window, "Keeper").unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "Mara")
        .unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    assert_eq!(harness.active_editor_selection_text().unwrap(), source);
    harness.click_text(window, "← Back to writing").unwrap();
    assert_eq!(harness.active_editor_selection_text().unwrap(), "Mara");
    harness.click_text(window, "Draft").unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "progress")
        .unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness.click_text(window, "Draft").unwrap();
    harness
        .select_editor_text(window, EditorPane::Primary, "progress")
        .unwrap();
    harness.type_focused(window, "updated").unwrap();
    harness.click_text(window, "Keeper").unwrap();
    harness.click_text(window, "← Back to writing").unwrap();
    assert_eq!(harness.active_editor_tab_title().unwrap(), "Draft");
    assert!(harness.active_editor_body().unwrap().contains("updated"));
    harness
        .click_target(window, HarnessTarget::NewTab(EditorPane::Primary))
        .unwrap();
    let scratch = harness
        .active_editor_document_id(EditorPane::Primary)
        .unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness.click_text(window, "← Back to writing").unwrap();
    assert_eq!(
        harness
            .active_editor_document_id(EditorPane::Primary)
            .unwrap(),
        scratch
    );
    harness.hold_completions().unwrap();
    harness
        .type_into_target(
            window,
            HarnessTarget::EditorPrimary,
            "Unfinished scratch writing.",
        )
        .unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness.release_completions(false).unwrap();
    assert_eq!(harness.active_editor_tab_title().unwrap(), "Keeper");
    assert!(harness.contains_text(window, "← Back to writing").unwrap());
    harness.click_text(window, "← Back to writing").unwrap();
    assert!(
        harness
            .active_editor_body()
            .unwrap()
            .contains("Unfinished scratch writing.")
    );
    harness
        .click_target(window, HarnessTarget::NewTab(EditorPane::Primary))
        .unwrap();
    harness.hold_completions().unwrap();
    harness
        .click_target(window, HarnessTarget::BreakMenu)
        .unwrap();
    harness.press_key(window, HarnessKey::ArrowUp).unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness.release_completions(false).unwrap();
    assert_eq!(harness.active_editor_tab_title().unwrap(), "Keeper");
    harness.click_text(window, "← Back to writing").unwrap();
    let scene = harness.active_editor_body().unwrap();
    assert!(scene.contains("data-kind=\"scene-break\""), "{scene}");
    harness
        .click_target(window, HarnessTarget::NewTab(EditorPane::Primary))
        .unwrap();
    harness.hold_completions().unwrap();
    harness
        .type_into_target(window, HarnessTarget::EditorPrimary, "Before ")
        .unwrap();
    harness
        .click_target(window, HarnessTarget::BreakMenu)
        .unwrap();
    harness.press_key(window, HarnessKey::ArrowUp).unwrap();
    harness.press_key(window, HarnessKey::Enter).unwrap();
    harness
        .click_target(window, HarnessTarget::EditorPrimary)
        .unwrap();
    // A second click at the same point can select text. This scenario appends
    // to the draft while its scene-break request is still pending.
    harness.press_key(window, HarnessKey::End).unwrap();
    harness.type_focused(window, "after").unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    let warning = harness.release_completions(false).unwrap_err();
    assert!(warning.to_string().contains("Breaks weren't added"));
    let draft_title = harness.active_editor_tab_title().unwrap();
    let notice = format!("{draft_title}: Breaks weren't added. Add them in the editor.");
    let draft = harness.active_editor_body().unwrap();
    assert!(draft.contains("Before after"), "{draft}");
    assert!(!draft.contains("data-kind=\"scene-break\""), "{draft}");
    assert!(harness.contains_text(window, &notice).unwrap());
    harness.close(window).unwrap();
    assert!(harness.has_window(window).unwrap());
    assert!(harness.contains_text(window, "Notifications").unwrap());
    harness.click_text(window, "Clear").unwrap();
    harness.click_text(window, "[S1] Keeper").unwrap();
    harness.type_focused(window, "A changed passage.").unwrap();
    assert!(
        harness
            .contains_text(window, "[S1] Keeper · changed")
            .unwrap()
    );
    harness.close(window).unwrap();
    harness.shutdown().unwrap();
}

#[test]
fn rejected_original_download_keeps_the_preview_editable_and_durable() {
    let run = IsolatedRun::new("research-original-rejected").unwrap();
    let project = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project, "Original research draft");
    let window = HarnessWindow::Project;
    select_assistant_mode(&harness, window, "Ask");
    harness.click_text(window, "Open Settings").unwrap();
    harness.click_text(window, "OpenAI-compatible").unwrap();
    harness
        .type_into(window, "https://example.com/v1", "http://127.0.0.1:8181/v1")
        .unwrap();
    harness
        .click_text(window, "Local endpoint does not require an API key")
        .unwrap();
    harness.click_text(window, "Save").unwrap();
    harness
        .click_target(window, HarnessTarget::Ribbon(RibbonDestination::Editor))
        .unwrap();
    harness
        .click_target(window, HarnessTarget::ToggleExplorer)
        .unwrap();
    select_assistant_mode(&harness, window, "Research");
    harness
        .click_target(window, HarnessTarget::AssistantConversationMenu)
        .unwrap();
    harness
        .click_target(window, HarnessTarget::AssistantAddSource)
        .unwrap();
    harness
        .type_into(window, "Source title", "Archive original")
        .unwrap();
    harness
        .type_into(window, "https://…", "https://127.0.0.1/source.pdf")
        .unwrap();
    harness.click_text(window, "Original file").unwrap();
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        harness
            .snapshot(
                window,
                std::path::PathBuf::from(root).join("research-original-preview"),
            )
            .unwrap();
    }
    harness.click_text(window, "Save").unwrap();
    assert!(
        harness
            .contains_text(
                window,
                "The source address resolves to a non-public destination."
            )
            .unwrap()
    );
    assert!(harness.contains_text(window, "Archive original").unwrap());
    harness.close(window).unwrap();
    harness.shutdown().unwrap();

    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project)).unwrap();
    if reopened.contains_text(window, "Explorer").unwrap() {
        reopened
            .click_target(window, HarnessTarget::ToggleExplorer)
            .unwrap();
    }
    select_assistant_mode(&reopened, window, "Research");
    assert!(reopened.contains_text(window, "Archive original").unwrap());
    assert!(
        reopened
            .contains_text(window, "https://127.0.0.1/source.pdf")
            .unwrap()
    );
    assert!(!reopened.contains_text(window, "The previous save may have completed. Check Research before trying again. Changes start a new import.").unwrap());
    reopened.close(window).unwrap();
    reopened.shutdown().unwrap();
}

#[test]
fn declared_original_survives_project_open_ordinary_save_and_reopen() {
    use parchmint_domain::{NodeKind, ProjectId, ResearchOriginal, ResearchSourceId};
    use parchmint_project_format::{CanonicalRelativePath, ContentHash, ProjectFormatCodec};
    use std::collections::BTreeMap;
    use std::time::Duration;

    let run = IsolatedRun::new("research-original-reopen").unwrap();
    let project_path = run.root().join("novel.parchmint");
    let harness = create_project(&run, &project_path, "Original research");
    create_document(&harness, "Research", "Archive source");
    harness.close(HarnessWindow::Project).unwrap();
    harness.shutdown().unwrap();

    let codec = ProjectFormatCodec::default();
    let manifest = codec
        .decode_manifest(&fs::read(project_path.join("project.toml")).unwrap())
        .unwrap();
    let (project, previous_paths) = codec
        .decode_domain_project(&manifest, ProjectId::from_bytes([33; 16]))
        .unwrap()
        .unwrap();
    let frontier = codec.decode_persistence_frontier(&manifest).unwrap();
    let source_document = project
        .nodes
        .iter()
        .find_map(|(_, node)| (node.title == "Archive source").then_some(node.kind))
        .and_then(|kind| match kind {
            NodeKind::Document(document) => Some(document),
            _ => None,
        })
        .unwrap();
    let source_id = ResearchSourceId::from_bytes([35; 16]);
    let text_source_id = ResearchSourceId::from_bytes([36; 16]);
    let mut project = project;
    let original = b"original\r\n\0\xffsource bytes".to_vec();
    let text_original = b"The saffron beacon was maintained by the harbor keeper.\r\n".to_vec();
    project.research_originals.insert(
        source_id,
        ResearchOriginal {
            document: source_document,
            filename: "archive.pdf".into(),
            media_type: "application/pdf".into(),
            source_url: Some("https://example.com/archive.pdf".into()),
            retrieved_at_unix_seconds: 123,
            byte_length: original.len() as u64,
            sha256: *ContentHash::of_bytes(&original).as_bytes(),
        },
    );
    project.research_originals.insert(
        text_source_id,
        ResearchOriginal {
            document: source_document,
            filename: "keepers.txt".into(),
            media_type: "text/plain".into(),
            source_url: Some("https://example.com/keepers.txt".into()),
            retrieved_at_unix_seconds: 124,
            byte_length: text_original.len() as u64,
            sha256: *ContentHash::of_bytes(&text_original).as_bytes(),
        },
    );
    let original_path = CanonicalRelativePath::parse(format!(
        "research/originals/{}.bin",
        parchmint_domain::encode_stable_id(source_id.as_bytes())
    ))
    .unwrap();
    let text_path = CanonicalRelativePath::parse(format!(
        "research/originals/{}.bin",
        parchmint_domain::encode_stable_id(text_source_id.as_bytes())
    ))
    .unwrap();
    let mut existing = BTreeMap::from([
        (original_path.clone(), original.clone()),
        (text_path.clone(), text_original.clone()),
    ]);
    for name in ["styles.css", "dictionary.txt"] {
        if let Ok(bytes) = fs::read(project_path.join(name)) {
            existing.insert(CanonicalRelativePath::parse(name).unwrap(), bytes);
        }
    }
    let bodies = previous_paths
        .documents
        .iter()
        .map(|(id, path)| {
            (
                *id,
                fs::read_to_string(project_path.join(path.as_str())).unwrap(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let encoding = codec
        .encode_domain_project_with_frontier(
            &project,
            &bodies,
            &existing,
            &previous_paths,
            &frontier,
        )
        .unwrap();
    for (path, resource) in &encoding.resources {
        let target = project_path.join(path.as_str());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, &resource.bytes).unwrap();
    }

    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project_path)).unwrap();
    assert!(
        reopened
            .contains_text(HarnessWindow::Project, "Research")
            .unwrap()
    );
    if !reopened
        .contains_text(HarnessWindow::Project, "Archive source")
        .unwrap()
    {
        reopened
            .click_text(HarnessWindow::Project, "Research")
            .unwrap();
    }
    reopened
        .click_text(HarnessWindow::Project, "Archive source")
        .unwrap();
    reopened
        .click_target(HarnessWindow::Project, HarnessTarget::ToggleExplorer)
        .unwrap();
    select_assistant_mode(&reopened, HarnessWindow::Project, "Research");
    let exported = run.root().join("exported-source.pdf");
    reopened.set_next_path_selection(&exported);
    reopened
        .click_text(HarnessWindow::Project, "Save original: archive.pdf…")
        .unwrap();
    assert_eq!(fs::read(exported).unwrap(), original);

    // Exercise the real project query and local provider boundary with a
    // loopback test server; no external service or credential is used.
    let (endpoint, receiver, server) = local_assistant();
    select_assistant_mode(&reopened, HarnessWindow::Project, "Ask");
    reopened
        .click_text(HarnessWindow::Project, "Open Settings")
        .unwrap();
    reopened
        .click_text(HarnessWindow::Project, "OpenAI-compatible")
        .unwrap();
    reopened
        .type_into(HarnessWindow::Project, "https://example.com/v1", &endpoint)
        .unwrap();
    reopened
        .click_text(
            HarnessWindow::Project,
            "Local endpoint does not require an API key",
        )
        .unwrap();
    reopened.click_text(HarnessWindow::Project, "Save").unwrap();
    reopened
        .click_target(
            HarnessWindow::Project,
            HarnessTarget::Ribbon(RibbonDestination::Editor),
        )
        .unwrap();
    reopened
        .type_into_target(
            HarnessWindow::Project,
            HarnessTarget::AssistantDraft,
            "Who maintained the saffron beacon?",
        )
        .unwrap();
    reopened
        .click_target(HarnessWindow::Project, HarnessTarget::AssistantSubmit)
        .unwrap();
    let payload = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(payload.contains("saffron beacon was maintained"));
    assert!(payload.contains("keepers.txt"));
    assert!(!payload.contains("original\\r\\n\\u0000"));
    server.join().unwrap();
    let mut incomplete_context = None;
    for _ in 0..100 {
        incomplete_context = (1..=48)
            .map(|count| format!("Context ({count}) · incomplete"))
            .find(|label| {
                reopened
                    .contains_text(HarnessWindow::Project, label)
                    .unwrap()
            });
        if incomplete_context.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let disclosure = incomplete_context.expect(
        "assistant result must visibly mark context incomplete when an original cannot be searched",
    );
    reopened
        .click_text(HarnessWindow::Project, disclosure)
        .unwrap();
    assert!(
        reopened
            .contains_text(
                HarnessWindow::Project,
                "The saffron beacon was maintained by the harbor keeper."
            )
            .unwrap()
    );
    assert!(
        reopened
            .contains_text(
                HarnessWindow::Project,
                "archive.pdf: this source format is not yet searchable."
            )
            .unwrap()
    );
    if let Some(root) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
        reopened
            .snapshot(
                HarnessWindow::Project,
                std::path::PathBuf::from(root).join("assistant-original-evidence"),
            )
            .unwrap();
    }
    assert_eq!(
        fs::read(project_path.join(text_path.as_str())).unwrap(),
        text_original
    );
    reopened
        .click_target(HarnessWindow::Project, HarnessTarget::ToggleExplorer)
        .unwrap();
    create_document(&reopened, "Manuscript", "Chapter after source");
    reopened.close(HarnessWindow::Project).unwrap();
    reopened.shutdown().unwrap();
    assert_eq!(
        fs::read(project_path.join(original_path.as_str())).unwrap(),
        original
    );

    let reopened =
        DesktopInteractionHarness::launch(run.root(), LaunchRequest::open(&project_path)).unwrap();
    assert!(
        reopened
            .contains_text(HarnessWindow::Project, "Chapter after source")
            .unwrap()
    );
    assert_eq!(
        fs::read(project_path.join(original_path.as_str())).unwrap(),
        original
    );
    reopened.close(HarnessWindow::Project).unwrap();
    reopened.shutdown().unwrap();
}
