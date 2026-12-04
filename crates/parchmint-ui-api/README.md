# `parchmint-ui-api`

**Purpose:** Define framework-neutral UI values and services for one project
session. The desktop assembles implementations; the UI owns presentation state.

## Interface

`ProjectUiPorts` groups query, command, persistence, History, recovery, search,
export, editor, spelling, preference, and workspace services. `access()` validates
the session generation and returns `ProjectUiAccess`; each service access checks
that the session remains current.

`ProjectSnapshotQuery` returns structure, all document summaries, and loaded
bodies. `snapshot_with_documents` loads all live bodies for background operations
such as Export and History. `ProjectWorkflowPort` exposes multi-step application
operations and results.

`ProjectSessionRegistry` issues and retires generation-tagged identities.
`PlatformServices` groups platform interfaces. `apply_appearance_events` delivers
numbered theme snapshots in stable window-ID order. See [lib.rs](src/lib.rs).

The optional assistant workflow port receives a captured request and exact open
editor projections. It returns revisioned evidence and provider output; the UI
must still reject stale session/request results and validate any proposed action.
Explicit pinned and excluded context nodes are captured with each request;
desktop resolves their current descendants and must honor exclusions for notes
and previous conversation as well as project passages. An optional evidence
scope limits Ask; Check always also includes its separate target.
Selection-only requests capture bounded editor text and its revision at send
time. With `selection_is_exclusive` they omit conversation history, and Check
retains its separate target. Nonexclusive selection attachments preserve history and other
explicit references. History carries captured prior context plus complete transitive
document IDs; results preserve that provenance for later scope/exclusion checks.
Unknown legacy provenance is represented by None, not an empty document list.
Ask and Research share same-provider history, including notes-derived answers;
desktop bounds retained pairs and historical excerpts. Historical source IDs and
anchors are not current citation or action targets.
Retrieved documents automatically include their current notes within the shared
context limits, including selection-only context. Legacy explicit note scopes can
add notes and remain bound to a project revision and hierarchy identity; they
cannot remove the notes belonging to a read document. Exclusions still constrain
retrieval. Ask is read only and rejects note creation and legacy edit requests.
Research can read explicit references and generate or search; application writes
are reviewed Research imports with a validated Research destination. Navigation
actions name a source ID from the captured response context.
Check results may include locally validated findings and evidence; older saved
results remain readable without them.
The optional progress callback delivers transient, unverified text; only the
returned final result may be persisted or used for citations and actions.

## Session boundary

Recreated sessions receive newer generations. Old ports cannot authorize work
against a replacement even if its logical ID is reused. The UI also checks
request and mount generations when async results arrive.

Service methods expose ParchMint types. Widgets, renderer types, storage-library
values, editor-engine values, and native handles stay in implementation crates.
The desktop owns the startup lifecycle interface.

The optional GitHub Sync port exposes a session status and requests to sync,
review, choose a version, and apply that review. The desktop probes the remote
without replacing open editor sessions. The UI holds the input interlock while
applying a verified incoming checkpoint and remounts the active tabs when the
adoption generation advances. Review choices are associated with the exact
input checkpoints. The desktop validates edited chapter choices and exposes
that option only for plain paragraphs without notes.

Research passage edits reuse the session-only edit target in a completed result
with an `edit_research_document` call (source ID, original, replacement). The UI
presents the captured original and replacement; Apply revalidates the live Research
destination and exact revision/text. Saved chats retain the response but not an
executable target, so reopening never replays an edit.
