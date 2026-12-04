# `parchmint-desktop`

**Purpose:** Build the `parchmint` executable and connect UI, editor, storage,
and platform services into one production application.

## Interface and lifecycle

`DesktopBootstrap::production` assembles services. `run` loads preferences,
opens the requested or most recent project, and enters the UI driver. First launch opens **My Writing** in the application-data directory. Failed
reopening falls back to that workspace; the project title opens the project menu. The executable
accepts a project path, `--help`, `--version`, and `capture` for native screenshots.
See [main.rs](src/main.rs) for arguments.

[production.rs](src/production.rs) separates service construction, project-session
ownership, platform callbacks, and UI adapters. Each open project has one write
lease, session, and window; opening it again focuses that window. Another process
must acquire the same project lock to write.

Startup service work runs away from the UI loop. Async results carry their window
and session generation. Closing waits for the final save; failure leaves the
window and draft open with retry, keep-working, and exit-without-saving choices.
Exiting without saving releases the project lease and preserves existing recovery
records.

Assistant conversations and drafts live in
`.parchmint/assistant/conversations.json` inside the project. Writes are coalesced and flushed
before a request is sent and before project close. Interrupted requests are
retained for review and are never resent automatically. The store contains
conversation text, drafts, and cited context, so copying or sharing the complete
project also copies its assistant history. Credentials remain in the OS credential
store or session-only memory and never enter the project. Assistant history is
not part of manuscript export or ParchMint History checkpoints; restoring a
checkpoint leaves the current conversations intact.

The UI debounces typing before creating a history snapshot. The persistence
worker shares an immutable snapshot with the queue and serializes directly into
the versioned JSON envelope, avoiding another full clone and intermediate JSON
tree. Failed writes retain the previous file and remain available for retry.

On first open, an existing application-data history for the project's ID and
canonical path is validated and durably copied into the project. The original
remains available for manual recovery, with an adjacent `.migrated` marker that
prevents automatic reimport, including after deleting project-local chats.
Existing project-local history always takes precedence. Invalid or oversized
history is preserved and reported rather than replaced. Retained directory handles
and identity checks reject replaced, symlinked, or reparse directories before
publishing writes. Version-1 and version-2 histories retain their conversations
and workflow provenance when upgraded to the unified version-3 history format.

ChatGPT plan connections are separate from API-key authentication. The browser
flow persists a nonsecret installation ID and verified account registrations in
application data/preferences; OAuth tokens use the OS credential store through
the chunked, transaction-locked `parchmint-chatgpt-auth` adapter. Each saved
registration has its own opaque key and distinct display label. Reconnecting a
saved account reuses only that registration; **Add another account** starts a new
registration. Sign-out retains registration metadata and any separate API key,
but never switches billing methods automatically.

Only one ParchMint process may use ChatGPT at a time. Before connecting, listing
models, copying a bearer, or disconnecting, the desktop acquires a nonblocking
OS lock on the empty application-data `chatgpt/process.lock` file and retains
the handle until process exit. Another instance reports that ChatGPT is in use;
it cannot clear shared connection preferences or revoke the owner's credentials.
The lock is retained after sign-out because outstanding workers may still hold
previously copied bearers. Do not remove the lock file while ParchMint is running.

Sign-in workers honor cancellation and reject stale settings before activating
an account. Disconnect cancels assistant requests across project windows before
clearing the connection. Plan requests have no API cost estimate or local API
spending cap. A reported plan usage limit pauses further requests for that
registration in the running process until the author explicitly chooses **Try
again**; clearing the pause never replays a request. Ask and Research continue the
same-provider conversation, including prior answers and bounded captured passages
and document notes. History keeps at most 40 recent exchanges and 96 KiB; visible
notices report shortened or scope-omitted history. Complete transitive document
provenance prevents prior answers or captured references from bypassing current
exclusions or evidence scopes. Legacy turns with unknown provenance are omitted
when such restrictions apply. Historical excerpts have no current citation IDs or
action targets. Each retained turn replays at most eight excerpts and 16 KiB of
reference text. Nonexclusive revision-bound selection attachments preserve other
references and history; legacy selection-only requests omit history. Research
omits incidental editor selections; explicit references,
attachments or context scope include that project material and its notes. Without
new references it sends the author's request and eligible history, without reading
additional project excerpts. Research can generate material without external sources
or optionally search the web; reviewed saves remain confined to Research. Ask is
read only and rejects legacy note-creation and
edit-proposal requests. Retrieved documents automatically include bounded notes.
Navigation tool calls refer only to source IDs captured in the current request.

## Connect GitHub configuration

Register a GitHub App and enable device flow. Grant repository Contents
read/write access and install it on selected private repositories. For creation
from the desktop, grant **Repository creation** write permission when available.
Writers can also create an empty private repository on GitHub and add
it to their app installation.

Set `PARCHMINT_GITHUB_CLIENT_ID` to the app's **public client ID** when building
the desktop. Set `PARCHMINT_GITHUB_APP_SLUG` to the app's URL slug so **Grant
repository access** opens its installation page. Without the slug this action
opens the user's GitHub installation settings. Runtime values override the
embedded configuration for development. The desktop stores the access and refresh
tokens together in the system credential store and renews expiring access in
the background. Revoked access or an expired refresh token requires sign-in. Test
with a disposable repository and synthetic project.
[GitHub App device flow](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app) ·
[Repository creation](https://docs.github.com/en/rest/repos/repos#create-a-repository-for-the-authenticated-user) ·
[Token rotation](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/refreshing-user-access-tokens)

## Test controls and diagnostics

Tests inject services through `DesktopBootstrap::new` or
`production_with_controls`. The `interaction-harness` feature exposes
`DesktopInteractionHarness` for production widgets with controlled OS responses.
Normal startup disables fault controls and observations; disabled paths take no
locks and construct no observations.

The default `diagnostics` feature records warnings and errors. Debug and harness
builds also record traces and timing summaries. The default `gpu-renderer`
feature tries Iced's GPU renderer and falls back to `tiny-skia` when no adapter
is available. Set `ICED_BACKEND=tiny-skia` to select software rendering.
Build with `--no-default-features --features gpu-renderer` to omit logging while
retaining GPU rendering. See [diagnostics](../parchmint-diagnostics/README.md)
for limits.

The opt-in `renderer-verification` feature checks every native software-rendered
frame for stale pixels; see the [renderer guide](../../third_party/iced_tiny_skia-0.14.1/README.md#verify-the-patch).
Use it for visual checks, not benchmarks.

Logs use `logs/parchmint-debug.log` below these application-data directories:

| Platform | Directory |
| --- | --- |
| Linux | `$XDG_DATA_HOME/parchmint`, or `~/.local/share/parchmint` |
| macOS | `~/Library/Application Support/ParchMint` |
| Windows | `%LOCALAPPDATA%/ParchMint/Data` |

Dialogs show a short explanation; logs retain technical causes without document
text. See [packaging](../../packaging/README.md) for isolated release builds.

An explicit Research edit request can propose one bounded replacement in a
referenced Research document. Provider arguments contain a current source ID,
exact original text, and a single-paragraph replacement; document identity, range,
and revision are derived locally. The preview and target remain session-only.
The native Apply action rechecks Research membership, the mounted document,
revision and exact text before applying one undoable editor command.

Assistant configuration forwards the saved Ask and Research system prompts to
the provider unchanged. Prompt size validation runs before credential writes.
Editing a prompt does not expand project access or permit additional actions.
