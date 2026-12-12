# User guide

ParchMint keeps your novel in a local project folder. The workspace combines
rich-text writing, an outline, planning details, search, History, and export.
See [installation](install.md) for release downloads and setup.

Shortcuts use **Ctrl** on Windows and Linux or **Command** on macOS, called the
*primary modifier* below.

ParchMint opens your most recent project directly. On first launch it opens
**My Writing**, a local workspace in the application-data directory. Use the
project title menu to create or open another project. The assistant and Notes
sidebar starts hidden; the notes button in the status bar reveals it.

## Create or open a project

ParchMint reopens your most recently opened project. If it cannot open, the app
opens the local **My Writing** workspace.

Click the project title at the top left to create or open another project, or
choose a recent project. Narrow windows show the project icon instead. Deleted
project folders are removed from recents when the chooser opens.

Choose **Create Project**, enter a title, and choose a folder. New projects contain
one Manuscript document, **Untitled Document**, and empty Lore and Research sections.
Each project has one writable session; opening it again focuses its existing window.

## Navigate the workspace

| Area | Use |
| --- | --- |
| Explorer | Navigate documents while writing in Editor |
| Editor | Write and format documents in tabs |
| Overview | Create the project structure, edit planning details, and rearrange cards |
| Assistant and Notes | Ask questions, check continuity, research sources, and navigate annotations |

The icon rail on the left opens **Editor**, **Overview**, **History**,
**Recently Deleted**, **Export**, and **Settings**. Hover an icon for its label.
The ParchMint logo opens project creation, opening, and recent projects.
The project name beside it opens the same menu when Explorer is visible.
The logo remains available when Explorer is collapsed. The status bar shows
counts, save state, and sidebar controls.

Drag dividers to resize sidebars. Press **F6** to move focus between
workspace regions.

Layout, open tabs, scroll positions, and expanded groups are remembered when you
save content, use **Save**, or close the project. Navigating alone does not save
the project or create a History revision.

## Organize documents

In Overview, each creation placeholder has two halves: the document icon creates
a document; the group icon creates a group in that location. Enter confirms its
name; Escape discards the new item before it is created. Then write its synopsis.
Click any synopsis or metadata value to edit it; click elsewhere or press Escape
to finish. Right-click a group’s header or the space around its cards to create
items inside it; right-click the Overview background to create at the section root.
Explorer’s right-click menu also supports creation. Groups can contain groups
and documents. Choose **Rename** from an item’s context menu or press **F2**;
Enter confirms and Escape cancels.

Drag rows before or after siblings, into a group, or between Manuscript, Lore,
and Research. **Shift** selects a range; the primary modifier adds individual rows.
Copy and paste duplicates selected documents. Cut and paste moves them.

A single click opens a document as a replaceable preview tab. Double-click,
press **Enter**, edit, or deliberately open it to keep the tab. Manuscript, Lore,
and Research documents open in the same editor. Closing a tab leaves its document
in the project. Use Explorer to rename, copy, move, or delete documents.

Tabs fit their titles; the overflow button lists documents that do not fit.
The editor's upper-right button expands it into a temporary focus view.
Focus view hides the navigation rail, tabs, breadcrumbs,
sidebars, and status bar. The native titlebar also hides when the window is
maximized; a floating window keeps its titlebar. Fullscreen remains fullscreen.
**F11** also toggles focus view.
Choose **Exit focus** in the top bar or press **Escape** to restore the layout.
The editor has a **+** button for a new tab (primary modifier plus **T**).
Start writing before choosing a location. **Save** (primary modifier plus **S**)
asks for a name and a location in Manuscript, Lore, or Research. Expand folders in the
location tree to choose a parent. Tab moves between locations; Left and Right
collapse or expand the focused folder. Closing a changed draft
offers Save, Don’t Save, and Cancel. Empty, unchanged tabs close without creating
project documents. Drafts receive autosave and recovery protection; their words
are excluded from manuscript totals and export until filed in Manuscript.
Choosing **Don’t Save** discards the draft without adding it to Recently Deleted.

Overview has its own section switch and group disclosures. Collapsing
Explorer groups does not hide cards. Explorer hides while Overview is open.
Document cards sit beside each other when space permits. Each group is a larger
card enclosing its nested groups and documents. Click synopsis or metadata text to edit it, drag a title
to reorganize, or double-click a document title to open Editor.
Collapsed cards have a fixed size, with a synopsis preview and the fields chosen for
collapsed cards beside it; missing values appear as dashes. **Expand details**
grows the card vertically to show the full synopsis and every field. Metadata stays
in its separate column with field names above values. Several cards can stay expanded
at once; each expands smoothly in place. Creation placeholders match the card size
with muted icons and dashed outlines. Card word counts come from document text;
groups total their descendants, including collapsed groups.

After naming a new card, focus moves to its synopsis. While writing a synopsis,
press the primary modifier plus **Enter** to add the next document in the same
group; add **Shift** to create a group.

Click a group heading to expand or collapse its children. Its synopsis and metadata
always remain fully visible above the children. Wide groups arrange metadata in up
to three columns beside the synopsis; narrower groups use fewer columns.
Drag onto the left or right half of a document card to insert before or after it.
In a single column, use the upper or lower half. A group’s upper and lower edges
place items before or after it; its middle accepts items inside the group and expands it.
The dragged card follows the cursor while surrounding cards preview its placement.
Explorer keeps its rows in place and marks the proposed destination. Release to keep the move; press **Escape** or leave the drop area to
restore the original layout. Groups opened for the preview also return to their
previous state when cancelled. Modifier selection, cut and paste, and Undo work
with the shared Explorer selection.

## Write and format

The formatting controls in the top bar act on the focused editor pane. Paragraph
styles, bold, italic, lists, links, and notes stay directly accessible. The list
button inserts bullets; its adjacent arrow offers bulleted and numbered lists.
When space permits, font family and size, underline, strikethrough, block quotes,
alignment, line spacing, and breaks also appear in the toolbar. In narrower
layouts, **Format** holds these controls. Click outside the panel or
press Escape to dismiss it. Hover over an icon to see its action. Formatting
toggles show their active state and apply to subsequent typing when no text is selected.

Hover a link to see its destination, Ctrl+click (Command+click on macOS) to open it,
or choose **Copy link address** from its context menu.

Font family and size apply to selected text or subsequent typing. Their controls show the effective font at the cursor, including inherited style values. Choose
**Style default** for family or **Auto** for size to inherit the paragraph style.
Copy and cut currently place plain text on the system clipboard. Rich-text paste
retains supported formatting, including ParchMint's font attributes.

Word counts update as you write. In Editor, the status bar labels the current
Document or text Selection count. In Overview, Selected totals the selected
chapters and groups without counting overlapping selections twice. Manuscript
shows all manuscript document text; Lore and Research are excluded. Synopsis and metadata never contribute to word counts.

Create and edit paragraph styles from **Manage Styles** at the bottom of the style dropdown.
Manage metadata with **Fields…** in Overview; new fields appear on outline rows.
Settings contains appearance and dictionary controls. In the Styles and Fields dialogs,
**Save** applies your changes; **Cancel** asks before discarding changes only when
the dialog has changes to lose. Editing a field
or pressing **Enter** updates the dialog's draft. The style preview remains visible
while the properties scroll. Built-in styles show effective values and have a separate
**Reset to defaults** button. Custom styles inherit from their selected parent;
**Reset** beside an overridden property restores inheritance. Use **+ New** to add
an entry and the trash icon to delete a custom style or metadata field. The metadata
editor also controls field order and applicability. Drag fields across the divider
between **Shown on collapsed cards** and **Hidden until expanded** to change their
card visibility. New fields start in the hidden section. Expanded cards show all fields.

## Add notes to writing

Select text and choose **Add note** in the small toolbar beside the selection.
You can also choose **Add note** from the editor context menu or use its keyboard
shortcut. Type in the popover and press **Enter** to add the note; use
**Shift+Enter** or **Alt+Enter** for a line break. The note stays anchored to the
selected text, outside exported manuscripts.

Hover anywhere along an annotated line between the selection's endpoints to see
its notes. Click a note body in the popover or **Notes** sidebar to edit it.
Press **Enter** to save, **Escape** to cancel, or **Shift+Enter** or **Alt+Enter**
to insert a line break. The sidebar shows a card for each note, with its quoted
text set apart from the note body. Click the quote or card margin to open the
annotated passage in the editor. The trash button deletes a note after
confirmation. Selecting a group shows notes from all its documents, labeled by
document title. Older projects with comment threads retain every saved message
as a separate note at the original anchor.

A draft stays attached to its original document and selection while you consult
Research. If that document changes before submission, ParchMint keeps the draft
and asks you to select its text again.

## Use the assistant

Open the sidebar with the status-bar notes button and choose **Assistant** or
**Notes**. In **Settings → AI assistant**, choose OpenAI, Anthropic, or an
OpenAI-compatible endpoint and save your own API key. Settings indicates when an
API key is already saved; leave the key field blank to keep it. Keys are kept in
the operating system's credential store, or in memory for the current session if
you choose that option. A compatible local endpoint can be used without a key.
Each provider requires its own account and key; OpenAI credits do not pay for
other providers. For a restricted OpenAI key, allow List models Read, Model
capabilities Request, and Responses API Write.

Choose a default model with the same searchable picker in Settings or the
assistant panel. The picker shows conversation models and keeps the current
selection visible. Selecting a model in the panel saves it immediately. The
panel always shows the saved model; Settings model choices take effect when you
save Settings. Model lists are cached for five minutes per connection while the
window is open. Existing choices remain usable during refresh; **Refresh models**
retries discovery explicitly. Provider, endpoint, and account changes use separate
catalogs. If discovery is unavailable, check the connection and refresh; the
current model remains visible.
Different providers and models support different capabilities.

Expand **System prompt** in AI Settings to view and edit the complete prompt for
**Ask** or **Research**. Each mode has its own prompt, shared across projects.
**Restore default** restores the selected mode's full shipped prompt. Edits and
restores take effect after **Save**. Prompts can contain up to 32 KiB of text;
larger drafts show an error and remain available to shorten.

Alternatively, **Continue with ChatGPT** connects an eligible ChatGPT plan.
Plan usage and API credits are separate billing paths; connecting a plan does not
spend an API key's credits. Settings lets you select a saved ChatGPT account,
add another, or disconnect. The assistant shows when it is using a plan and links
to ChatGPT usage settings. If a plan or app limit is reached, review usage there
and choose **Try again** before sending a new request. ParchMint does not replay
the interrupted request or switch billing paths automatically. Only one ParchMint
process at a time can use ChatGPT sign-in; close the other instance if prompted.

Choose **Ask** or **Research** in the composer footer beside the model selector.
You can change the mode within a conversation. Open **Conversations** with the
speech-bubbles button to see the full conversation list, including message previews and
running requests. Search matches conversation titles and their previews. Select
a row to reopen that chat, or start a new conversation. Use a row's **⋯** menu or
right-click it to rename or delete that conversation; deleting asks for
confirmation. Managing another row keeps your active chat and draft in place.

New chats receive a short title from their first question; the first answer can
refine it. Titles are created locally without another AI request. A name you set
yourself is kept. Drafts, context restrictions, and pending requests stay with
their conversation. A new conversation inherits the current context
restrictions; its history starts empty.
Starting a new chat reuses an unnamed, empty conversation. A manually named chat,
unsent draft, interrupted request, or pending note is kept as a separate chat.
Press **Enter** to send and **Shift+Enter** to add a line. While a request is
running, you can draft the next question or use **Stop** to cancel the current
request. Answers display Markdown formatting, including headings, emphasis,
lists, and code. Drag across an answer to select text, then copy with the normal
Copy shortcut. Links are underlined and use the accent color.
Long chats initially display the latest 20 replies. Scroll toward the beginning
to reveal earlier replies in batches, or use **Load earlier**. This changes what
is displayed; it does not remove saved messages or change the history sent with
your next question.
When you scroll up, a down-arrow button returns to the latest turn. New responses
keep your reading position; sending a new question returns to the latest turn.
At the start of the composer, **Up** recalls earlier prompts from this chat.
At the end of a recalled prompt, **Down** moves forward; moving past the newest
prompt restores your unfinished draft. Editing a recalled prompt starts a new
draft. Arrow keys otherwise move through text normally, and reference suggestions
take priority while open.

Highlight an editor passage and choose **Attach selection to assistant** in its
floating toolbar. A removable reference chip holds that captured passage without
inserting it into your question. Changing the editor selection does not change
the attachment. Edits elsewhere can move the passage without invalidating it.
If the attached text itself changes, or its original editor session closes,
reattach the passage before sending.

Type **@** to find a document or group by name. Use the arrow keys to choose a
match, **Enter** or **Tab** to attach it, and **Escape** to dismiss the suggestions.
Attached references appear as removable chips above the question and prioritize
that material within the context limit. Groups include their documents.
Right-click a reference for **Remove reference** or **Exclude reference**. In
Ask, **Only this reference** restricts project context to that
document or group. Excluded references and existing context restrictions remain
visible as chips and can be removed. Exclusions apply to documents and their
notes and take precedence over attached references.

**Ask** is read-only: it answers questions about your writing, helps brainstorm,
and discusses continuity without changing documents, notes, or project structure.
Ask for a continuity review in the same conversation. It can offer a link to open
a referenced document. Ask selects relevant Manuscript, Lore, and Research
passages, including current open-editor text. Retrieval uses text matches, so it
can miss relevant material that uses different words. It can follow a small
number of names from relevant identity statements; these are search hints, not
established canon. When space permits, immediately adjacent authored paragraphs
are also included. Those paragraphs can describe different events.

Notes attached to documents included in the context are read automatically,
including the open document's notes when it supplies context. There is no
separate notes permission step.
Notes respect the same scope and exclusions. A request can include up to 16
note messages, each limited to 1,200 characters; notes and other excerpts share
a 64 KiB context limit. ParchMint indicates when material is omitted.

Ask and Research continue the same conversation, including earlier answers,
references, and document notes sent to the same provider connection. Each request
keeps up to 40 recent question-and-answer pairs within 96 KiB, with bounded
excerpts from earlier references. ParchMint reports when history is shortened.
Historical excerpts may describe older revisions; only the current request's
sources can supply new project citations or document actions.

Context restrictions also apply to history. ParchMint omits any earlier turn
that depends on an excluded or out-of-scope document, including dependencies
inherited from earlier answers. Older saved turns with unknown document
provenance are omitted while restrictions apply. Notes-derived answers remain
available when their documents are allowed.

Unchanged instructions and earlier exchanges form a stable request prefix,
which providers may cache automatically. ParchMint does not request extended
cache retention or server-side conversation storage.

**Context** reveals the excerpts sent with an answer, including passages the
model did not cite. Source links open the cited document and, for newly retrieved
authored passages, select the matching text when its revision is still current.
Older citations and extracted original sources open the associated document.
Changed evidence is marked and cannot be navigated as if it still matched.
After following a source, **Back to writing** returns to the original tab and,
when its editor session and revision still match, restores its selection and
scroll position. If the writing changed, ParchMint opens the current text without
applying the old position.

**Research** drafts and organizes research material, synthesizes attached project
references, and searches the web when external facts are needed. Web search is
optional; generated material without external sources is labeled accordingly.
Without new references or an existing context restriction, it sends your query
and eligible conversation history without reading additional project excerpts.
Explicit references and selection attachments supply project passages and their
notes. Selection attachments preserve the conversation and other references;
legacy selection-only requests omit history and limit the current evidence.
You can develop ideas across Ask and Research, then ask Research to synthesize
the discussion into notes. **Draft notes** requests a complete note from the
conversation when the composer is empty. **Save note…** on any answer opens an
editable note review inside the chat: set its title, destination, and Markdown
body, then choose **Save**. The saved document uses ParchMint's supported editor
formatting, with source links when supplied. Generated notes do not append the
prompt or a boilerplate footer. Cancel the current note review before starting
another import.
Research can save notes, source links, and original
sources only in Research; it cannot change Manuscript or Lore. Review the answer
and any sources before saving to a Research group.

To revise an existing Research document, attach it and explicitly ask for an
edit. Supported providers can propose a replacement for a plain-text passage,
shown as **Original** and **Proposed**. Open the linked document, then choose
**Apply to Research** to accept it, or **Discard** to leave the document unchanged.
Applying requires the original text and revision to still match and creates one undoable
edit. Proposals are limited to 1,200 characters and cannot replace formatted
passages, original source attachments, or notes. If the document changed, ask
again for a fresh proposal.

OpenAI Ask and Research and Anthropic Ask can show text while it is generated.
For compatible endpoints, enable **Stream responses** if the provider supports
it. Citations and Research save actions become available after the response
finishes. Anthropic Research shows completed responses; a paused search can make
up to two additional requests to finish, each of which may incur provider charges.

An original downloads an unchanged public HTTPS PDF or text source up to 64 MiB
and stores it in the project. The assistant can search UTF-8 plain text, Markdown,
HTML, or XHTML originals up to 8 MiB within extraction work limits. HTML is
extracted as text without executing scripts or rendering styles; inspect the
original when a detail matters. Non-ASCII HTML requires a UTF-8 declaration or
byte-order mark. Conflicting or unsupported encodings and XHTML that requires
DTD-defined entities cannot be extracted. PDF originals are saved but not yet
searchable. The assistant reports when an original cannot be searched. Select its
Research document and use **Save original** in the Research panel to save a copy
elsewhere. Source-link saves retain links and the access date without copying the
source. If web search is unavailable, you can enter a source link manually. If an
import was interrupted, check Research before continuing; changing the recovered
preview starts a new import.

Conversations, drafts, and Research import previews are stored in
`.parchmint/assistant/conversations.json` inside the project. They may contain
plain-text excerpts, so include this file when copying or backing up a project
and protect it like the manuscript. Project History does not include it. Existing
application-data conversations are migrated on first opening the project; the
old copy is retained for recovery. An interrupted request is shown when you
reopen the project and is not sent again automatically. Deleting a conversation
removes its saved conversation and draft.

For the supported priced OpenAI model, ParchMint estimates its own usage and
reserves an amount before sending a request. Configure the local limit, warning,
and UTC reset day under **Usage settings**. This estimate is not your account
balance and does not include spending by other app instances, apps, or devices.
Other models may have no available estimate or local dollar limit. Stopping a
request cannot guarantee the provider will not charge for work already submitted.

## Search and replace

Press the primary modifier plus **F** for Find in the editor. **Enter** and
**Shift+Enter** move between matches; **Escape** closes Find. The search button
beside the breadcrumbs below the tabs also opens Find. Both local and global
search focus their query box immediately; Escape dismisses either search.

Open **Global Search** in the Explorer header or press the primary modifier plus
**Shift+F**. Results are grouped by document; select a result to reveal its match.
Expand **Replace** to replace document text. Enter replacement text, review the
eligible matches, and include or exclude matches before applying the replacement.
An empty replacement deletes the matched text. Title, synopsis, and metadata
matches remain searchable but are excluded from replacement.

## Save and review History

ParchMint saves after editing becomes idle and during longer writing sessions.
Structural changes request a save immediately. The status bar shows unsaved,
saving, saved, or failed state. Choose **Save** or press the primary modifier
plus **S** to request a save now. If saving fails while closing, choose **Keep
working**, **Try again**, or **Exit without saving**. Exiting skips the final save;
existing recovery records remain available on reopening.

History adds a revision only when authored content or project settings change.
Named milestones can mark an unchanged version. Internal save counters do not
create revisions.

Choose **History** in the navigation rail to open project history.
For one document, right-click its Explorer entry or Overview card and choose
**History**. The page names the document and its location; switching panes does not change that target.
Document timelines include project milestones. The scope dropdown above the
timeline opens an expandable tree to select **Entire project**, a group, or a document.
Group views show changes within that branch; select a document or the whole project to restore. Opening History does
not save a draft.

Selecting a checkpoint compares that saved version with the current project,
including unsaved writing. Changed documents and groups appear in collapsible
sections matching the outline. Renames strike through the old title. Unchanged
items and lines are omitted. Content appears side by side, with changed words
highlighted; metadata, synopsis, notes, and export changes have separate compact
sections.
Formatting-only changes show HTML differences; project style changes show CSS.
**Restore project** replaces the whole project. **Restore document** replaces
only the selected document's text, formatting, and notes; its name, location,
planning details, other documents, and project settings stay unchanged. Both
actions ask for confirmation and create a new History entry if they change the
current project. A document cannot
be restored from a version that predates it.

Notifications appear at the bottom right without moving the workspace. Popovers
can be dismissed and expire after five seconds. Errors stay available in
**Notifications** until dismissed or cleared.

## Restore deleted or interrupted work

Delete removes an item from the outline. Ctrl/Cmd+Shift+Delete deletes the selected documents or groups. Use Undo immediately, or open
**Recently Deleted** to preview and restore it later.

After an interrupted session, ParchMint offers recovery when it finds edits newer
than the last completed save. Choose **Recover changes** to keep them or
**Open last saved version** to discard them. **Show technical details** reveals
records and revision information.

## Spellcheck and appearance

Misspelled words are underlined. Open a word's context menu for suggestions or to
add it to a dictionary. Spellcheck uses bundled en-US words and works offline.

In **Settings → Dictionaries**, select project or global scope to add, remove,
or search words. Project words travel with the project; global words apply to
all projects on this device.

**Settings → Appearance** offers System, Light, and Dark. System follows the OS
appearance. This choice applies to every window without changing manuscript
formatting or export. **Application zoom** adjusts the size of the interface and
editor display from 75% to 150%; **Reset** returns it to 100%. Zoom is saved for
all windows and does not change manuscript formatting or export. At larger zoom
levels, opening one sidebar closes the other when space is limited.
Enable **Reduce motion** here to make pane, card, tab, and
menu transitions immediate. This setting is saved for all windows.

## Export a manuscript

Choose **Export** from the application menu, select an output HTML file, review title, page-break, and
numbering options, then select **Export**. The result is one self-contained HTML
file containing the whole Manuscript. Lore, Research, Synopsis, metadata, and notes
are excluded. Use **Open** or **Reveal** after completion to inspect the file.

## Sync a project with GitHub

Open the project title menu and choose **Connect GitHub**. On a new computer,
sign in through your browser using the code shown in ParchMint. Once signed
in, select an empty private repository and choose **Connect repository**.
Use one repository per project.

If the list is empty, choose **Grant access…** or **New private repository…**.
If other repositories are already listed, open **Options** to find these actions.
Choose **Repository access** to give ParchMint access to an existing private
repository on GitHub, then refresh the list. Choose **New private repository…**
to create one when your account permits it.

Sync backs up saved History checkpoints, including the outline, manuscript,
lore, research originals, notes, project dictionary, styles, export settings,
recently deleted items, and milestones. Settings, credentials, window layout,
caches, unsaved recovery records, and assistant conversations and drafts stay
on your device. Reviews use a generated device label and the checkpoint ID.

Wait for **Synced** before switching computers. On the second computer choose
**Open from GitHub**, select the same repository, and choose a destination
folder. **Saved on this device** means your work is available locally. ParchMint
can save and recover writing while offline and retries pending transfers when
connected. **Sync now** checks immediately. If you close with sync pending,
another computer may still see an older version. **Disconnect GitHub** stops
transfers and keeps both your local project and the repository.

If both computers change the project independently, ParchMint combines changes
that fit together. When choices are needed, open **Review changes** to compare
the saved drafts with their common base. Choose a version for each change, or
edit a combined chapter when the option is available. **Decide later** saves
your choices and lets you keep writing. **Both drafts backed up** means ParchMint
confirmed both exact drafts on GitHub.

You can recover a pending draft through **Open from GitHub**. Select the
repository, expand **Recover a draft**, and open the checkpoint as a separate
copy. Once the drafts are combined,
select the combined entry in **History** and use **View originals** to inspect
or restore either checkpoint. Restoring makes a new History entry, so the
combined version remains available too.

## Move or back up a project

Close the project and copy its complete folder, including hidden files. This
preserves current writing, saved History, and recovery data. Open the copied
folder from the project title menu on the destination computer.

The search index is rebuilt in the device's application-cache directory and
does not travel with the project. Window and tab layout lives in the device's
application-data directory and does not travel with the project.

## Keyboard shortcuts

Open **Settings → Keyboard shortcuts** to search commands and change a binding.
Click a binding and press the desired combination; Escape cancels recording.
**Clear** disables a shortcut, **Reset** restores one default, and **Reset all**
restores the shipped keymap. Conflicting combinations show the command already
using them. Editor and Overview commands can reuse a combination because they
operate on different pages. Changes apply to all windows and persist across restarts.
Use Control, Alt, or Command with a key, or a function key; ordinary typing and
standard field navigation remain available. The table below lists common defaults.

| Action | Windows and Linux | macOS |
| --- | --- | --- |
| Create a project | Ctrl+N | Command+N |
| Open a project | Ctrl+O | Command+O |
| Save | Ctrl+S | Command+S |
| Close the current editor tab | Ctrl+W | Command+W |
| Close the current window | Ctrl+Shift+W | Command+Shift+W |
| Undo | Ctrl+Z | Command+Z |
| Redo | Ctrl+Y | Command+Shift+Z |
| Local Find | Ctrl+F | Command+F |
| Global Search | Ctrl+Shift+F | Command+Shift+F |
| Bold / italic / underline | Ctrl+B / Ctrl+I / Ctrl+U | Command+B / Command+I / Command+U |
| Add or edit a link | Ctrl+K | Command+K |
| Move between workspace regions | F6 | F6 |

Additional configurable shortcuts include Ctrl/Cmd+G / Ctrl/Cmd+Shift+G for the
next/previous local search match.
Ctrl/Cmd+Alt+F opens Fields.

Select manuscript text to add a comment or link from the small toolbar below it.
Links can point to a web address or a document chosen from the project tree. Internal
links follow documents through renames and moves. Search result headings collapse
or expand each document's matches; their breadcrumb shows where the document lives.
