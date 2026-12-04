# `parchmint-ui-iced`

**Purpose:** Own the Iced event loop, windows, widgets, and temporary UI state.
Project changes, saves, native actions, and rich-text editing use their owning
crate's interfaces through [ui-api](../parchmint-ui-api/README.md).
Use the [visual language](../../docs/design-language.md) for shared surfaces,
controls, typography, spacing, and icons.

## Interface

`run_native_desktop(NativeDesktopStartup)` runs the application. Startup and
lifecycle callbacks use ParchMint values; Iced events and window IDs stay internal.
`interaction-harness` exposes `NativeDesktopHarness` for headless input;
`visual-verification` enables deterministic `capture_visual` PNGs. Normal desktop
builds enable neither feature. The desktop selects Iced's GPU renderer when
available and keeps `tiny-skia` as a fallback. On Windows, the GPU renderer
requests low-latency presentation for writing. Set `ICED_PRESENT_MODE=vsync`
to use synchronized presentation if tearing is visible. Headless drivers select
`tiny-skia` for deterministic captures.

## Source map

| File | Responsibility |
| --- | --- |
| [shortcut_router.rs](src/shortcut_router.rs) | Resolve every shipped or reassigned shortcut from the shared command catalog; adapt text editing commands to the focused widget |
| [native.rs](src/native.rs) | Route input and completions to the owning window; apply editor commands against the originating view and selection |
| [project_workspace.rs](src/project_workspace.rs) | Explorer, Overview, notes, History, search, settings, export, and recovery presentation; shared tree selection and move validation |
| [editor_workspace.rs](src/editor_workspace.rs) | Editor tabs, local search, and note drafts |
| [project_runtime.rs](src/project_runtime.rs) | Resolve IDs from current snapshots and call application ports |
| [iced_project_surface.rs](src/iced_project_surface.rs), [iced_editor_surface.rs](src/iced_editor_surface.rs) | Render workspace state |
| [cards_layout.rs](src/cards_layout.rs), [card_frames.rs](src/card_frames.rs) | Card geometry, text measurement, and enclosing group outlines |
| [components.rs](src/components.rs), [design_tokens.rs](src/design_tokens.rs) | Shared controls and Iced theme mapping |
| [async_service_feeds.rs](src/async_service_feeds.rs) | Search, History previews, and recovery results |
| [history_project.rs](src/history_project.rs) | Compare checkpoint data with the current project on a worker |
| [native/worker_pool.rs](src/native/worker_pool.rs) | Four workers and at most 128 queued blocking jobs; overload errors without blocking input |

Export and restore use desktop-supplied workflow ports. Services with their own
workers retain their own queue limits.

## Drafts and delayed results

Assistant typing defers full-history snapshots until 300 ms of quiet, with a
two-second maximum during continuous typing. The existing deadline subscription
stops waking once the draft is queued. Send, conversation changes, and close queue
the current draft immediately; failed queueing keeps the draft and exposes Retry.

AI Settings exposes the full Ask and Research system prompts in a collapsible
editor. Edits and Restore default remain staged until Save, and changing modes
preserves both drafts. The editor is allocated only while expanded. Oversized
prompts remain editable with an explicit 32 KiB validation error.

New Explorer and Overview items stay as local name placeholders until Enter.
Escape removes the placeholder without a project mutation. Confirming submits
one creation command with its final title; snapshot reconciliation selects the
created node. Unrelated snapshots preserve an unconfirmed name.

Empty tabs remain local UI state. First edits promote them to protected drafts,
retaining input until the editor mounts. Explicit Save chooses a name and location;
closing a changed draft offers Save, Don’t Save, and Cancel. The internal Unfiled
root is never a navigation section. Discarded unfiled drafts do not create
Recently Deleted entries; undiscarded drafts remain available to crash recovery.
Discard uses the ordinary mutation/save lane, so it is durable before the UI
reports it as saved.

Note drafts retain their originating pane, mount generation, revision, and
selection; failed submission keeps the text. The Notes panel presents each saved
message as an independent note at its original anchor; older reply threads
remain readable without changing storage.
The anchored popover owns creation and editing.

Styles and metadata managers stage changes locally across snapshots. Save applies
the staged definitions; Cancel asks before discarding only when the draft differs
from its starting state. Built-in styles have
a separate Reset to defaults action, while custom styles can be deleted. Invalid
property values keep the dialog open. Repeated edits to a definition coalesce
before Save. Dictionary controls retain input until returned words confirm
the change; project words use commands and global words use preference ports.

Tab switches advance mount generations. Delayed results must match their target;
loaded bodies merge without replacing newer outline state. Project revisions
validate structure, while document operations validate document revisions.
Recovery recording can advance document state independently of outline changes.

Project mutations and saves serialize. Save results acknowledge captured revisions
and leave later edits dirty. Stale native completions cannot update closed windows;
close waits for the final save. History resolves IDs from the selected manifest
and compares live drafts, structure, comments, dictionary, and styles. Document
History opens from the clicked tab or outline entry, independently of editor
focus. Document restores replace that document's sessions while retaining other
documents' undo.

Loading notes for an Explorer group only hydrates missing documents and their
notes. It neither marks the project dirty nor enters the save lane. Re-submitting
unchanged project fields also avoids command dispatch and saving.

Overview has independent section and disclosure state. Groups share the document
card surface and enclose their nested contents. Group frames follow allocated row
heights during animations and remain continuous across virtualized windows.
Creation slots use muted icons, transparent fills, and dashed borders.
Group headings toggle their children; group synopsis and metadata remain fully
visible. The compact card morphs into a wide heading while descendants reveal
on the same timeline. Released heading space stays at the group bottom until
the children fill it, keeping following groups moving steadily. When a last
subgroup collapses, rows joining its compact row release their allocation on
that timeline, including the parent's creation slot and closing gap. Joining
cards and creation slots anchor their destinations to the compact row's first
card, so relayout cannot leave a stale vertical destination.
Document cards place a compact metadata grid below the synopsis.
Collapsed cards show fields marked visible, including dashes for empty
values; dragging between the named Settings sections changes that visibility with
the same threshold, floating copy, and drop indicator as cards. New fields start
hidden. Expanding a card reveals all details by growing vertically. Cards expand
independently with animated height allocation. Only the viewport and a short
overscan are mounted, and text measurements are cached across redraws. While
dragging, a floating card follows the cursor and a temporary tree previews its
placement.
Explorer keeps its rows stationary and marks the destination. Window-wide release
commits; cancellation discards the preview.
Explorer document drops open in the editor tab strip. The right sidebar shares
the existing Notes surface with the Ask and Research assistant modes. The mode
selector lives in the composer footer beside the model picker. Ask has no write
tools. Research offers reviewed saves and bounded passage replacements only in
Research documents; applying an edit rechecks the active mode, current section,
mounted document, revision, original text, and formatting.

The speech-bubbles button opens a full Conversations view. Search matches titles and
previews; row menus rename or delete a chat by its stable ID without changing
the active chat. Drafts, context restrictions, and pending workers stay with
their conversation. Automatic titles are derived locally from the first question
and can be refined by the first completed answer; manual names are preserved.
Titles persist with conversation history, while search and menu state are local
presentation state.
New chat reuses an unnamed, empty conversation. Rename and delete use the shared
context-action rows; only one conversation can be in action review at a time.
Prompt recall keeps a bounded per-chat submission history and restores the
unfinished draft. Unmodified Up at the absolute start and Down at the absolute
end avoid taking over multiline navigation; reference completions win first.
Rendered responses support cross-paragraph text selection and normal Copy.
The transcript initially mounts the latest 20 replies. Deliberate upward scrolling
near the beginning reveals 20 more; opening, resizing, and redraws do not expand
it. Expansion is local presentation state. Each mounted reply owns one cached
parsed/widget revision and text layout; unchanged workspace updates reuse it.
The desktop still reads the bounded conversation JSON file in full, so this is
lazy rendering rather than paginated storage.
Transcript items use stable turn keys so prepending pages and advancing the
recent-reply window preserve cached responses and text selection. The scroller
reports only transitions away from or back to the latest reply. Its local widget
operation preserves older reading positions as output grows, and explicit send
or Jump to latest requests reset scroll without recreating response trees.
Editor selection attachments capture revision-bound passages without replacing
the composer text or its other references.

Research retains the conversation while an editable note review is open. Draft
notes requests synthesis of the discussion; per-answer saves can review any
answer in Research mode. Only one import draft is active per chat, and pending
or uncertain saves cannot be replaced by a new source import.

Settings and chat share a searchable model picker with explicit context.
Settings stages a draft selection until Save; chat displays and changes the saved
model immediately while preserving any unfinished Settings draft. A picker
displays only a catalog matching its profile; discovery completions retain their
originating settings or chat context. Catalogs are cached by connection identity
with a five-minute TTL, in-flight request deduplication, retry backoff, and stale
choices retained during refresh. Settings and chat share the cache; late results
are generation checked. Credential labels distinguish saved keys
from keys held only for the current session without displaying the secret.

Spelling requests contain at most 4,096 scalars around a view's caret, including
large paragraphs. Cancellation is silent; service errors preserve their cause.
The [UI driver](../../tests/parchmint-ui-driver/README.md) checks these paths through
rendered controls and delayed completion delivery.

## Motion

One deadline subscription handles pending spelling, Inspector edits,
notifications, autosave, and recovery. Connected GitHub windows check sync
status separately to reflect background operations and apply incoming saves
when the editor is clean. Unchanged recovery projections are skipped.
Workspace layout stays in memory until
explicit Save, a completed content save, or close. Animations schedule their own frames.

`motion.rs` provides interruptible pane resizing, disclosures, card/tab reflow,
and small entrances. `motion/dismiss.rs` retains dialogs and context menus through
an exit before dispatching their closing action once. Toolbar menus and anchored
editor popovers also retain their closing surface. Reduced motion bypasses these
visual delays. Search retains a noninteractive outgoing result snapshot and moves
surviving rows when streamed groups insert above them. Widgets request redraws
only during transitions; typing and
pointer dragging remain immediate. Pane, reveal, and menu timelines invalidate
layout at most once for each redraw timestamp, even when Iced replays that event
to settle layout. Pane children stay mounted during focus and
sidebar changes. Screen navigation places page content and shared chrome at
their final positions immediately; Focus and sidebar toggles within a screen
still animate. Group surface tweens share the disclosure's start time so delayed
frames catch up to the same transition. Card drop targets use the same animated
bounds as the cards and enclosing group
frames. Blank cells beside a document target the position after that document;
remaining group space targets its innermost container, and the exterior trailing
gap targets a sibling after the group. Invalid hovers keep the source
vacancy unpainted and release without moving the item. Reduced motion
is an application preference. Headless workflows and captures settle motion;
frame-level tests cover intermediate geometry and input. Group disclosures retain
outgoing rows and reveal incoming content from the top, allocating space on a
shared reversible timeline. The interaction harness
can also advance a controlled frame clock for full-workspace motion captures.
Incoming panes retain readable text widths; moving cards draw as complete layers,
and drop placeholders stay at their destinations.

The pencil icon pack lives in `assets/pencil/`. The Iced wrapper caches SVG
handles and applies a muted neutral tint per theme. Imported vectors use centered optical
bounds and six translucent contours, reducing both parsing work and inconsistent sizing.
`scripts/normalize-pencil-icons.py` reproduces normalization from the original packs. The corrected additions pack supplies
the four inward arrows shared by card collapse and Exit focus. The main `parchmint-brand.svg` remains separate.

## Keyboard commands and branding

`parchmint-preferences::shortcut_commands` defines command IDs, labels, and
platform defaults and contexts. Editor and Overview commands may share a binding;
global commands conflict with both. Persisted overrides replace or disable entries in that catalog.
`shortcut_router` resolves both defaults and overrides before child widgets handle
keys, then publishes the same semantic command to `NativeDesktop`. Editing
commands use one focused-widget adapter for text fields, scratch editors, and
mounted documents; unconsumed commands fall back to the current project surface.
Disabled defaults are consumed so a widget cannot accidentally execute the old
binding. Settings records combinations, validates conflicts, and applies changes
only after durable preference storage succeeds. Context menus use the effective
bindings for their labels.

`assets/parchmint-brand.svg` is a transparent vector interpretation of the supplied typewriter artwork. The
navigation rail and launcher render the same artwork without an external path.

Location rows are shared by the draft-save tree and History scope menu. History
group filtering keeps only changes whose path includes that group. Notifications
occupy a bottom-right overlay and do not change workspace geometry. Splitter
release and window departure end resizing before hierarchy drag routing.

Selection actions appear below highlighted manuscript text. The Link dialog offers
Web and Document destinations; Document uses the shared hierarchy row controls.
Internal links store stable document IDs and resolve through the project navigation
path, so renaming and moving documents does not break links. Global search groups
can collapse independently without discarding matches or changing result counts.

Overview caches measured row layouts, visible IDs, and cumulative row offsets
across scrolling and hover redraws. Project edits, hierarchy changes, width
changes, and detail expansion invalidate the cache. Finding a viewport now uses
the cached offsets, and mounting reads only its visible IDs. Only visible rows
and a small overscan are mounted. Cards offer expansion only
when their full title, synopsis, or metadata exceeds the compact bounds.
The native Overview uses the shell's current dimensions to construct its grid
before the first paint, so navigation does not wait for a second layout pass to
show the selected section and card fields.
The large-outline unit test has an opt-in release timing report for cached
viewport layout and repeated drag previews:

```console
PARCHMINT_MEASURE_CARDS=1 cargo test --release --locked -j 1 -p parchmint-ui-iced --lib cards_window_bounds_a_large_outline_and_preserves_selected_rows -- --nocapture
```

These timings cover state updates and view construction, not native frame
rendering. Check card dragging in the release app as well.

Style controls enumerate the domain `StyleProperty` schema, which also generates
`StyleProperties` and inheritance merging. Add properties there rather than a
second UI list. Controls display resolved values; Reset removes the local override.
Metadata applicability and text-kind choices likewise use the domain enums.
Editor popovers use `anchored_popover`: fixed document anchors, viewport clamping,
and a continuous pointer region between the anchor and card.
