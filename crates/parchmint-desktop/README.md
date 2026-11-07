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
again**; clearing the pause never replays a request. Research requests discard
retained project selections, pins, notes, and conversation context before dispatch.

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
