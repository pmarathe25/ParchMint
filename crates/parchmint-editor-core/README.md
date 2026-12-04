# `parchmint-editor-core`

**Purpose:** Own the editable state shared by all views of one document and
produce deterministic snapshots for saves. This crate is independent of Iced.

## Edit flow

```text
editor command -> validate IDs and positions -> apply one engine transaction
  -> map anchors and view selections -> update undo and revision
  -> report changed blocks -> queue a project-file snapshot
```

The core owns stable block and comment IDs, styles, anchors, revisions, position
mappings, and undo. Its private `DocumentEngine` stores and edits rich text.
Each logical view records a selection; mounted adapters own pixel scroll,
viewport, focus, layout, and search and spellcheck decorations.

## Interface

`EditorCoreSession` opens documents, manages logical views, applies commands, and
reports `AppliedEditorChange`. `prepare_projection` captures an immutable revision
and semantic document in `PreparedEditorProjection`; `canonical` serializes that
revision on demand. See [lib.rs](src/lib.rs) for signatures.

Application callers use [editor-api](../parchmint-editor-api/README.md).
[document_engine.rs](src/document_engine.rs) keeps engine types, IDs,
transactions, undo records, and storage private. Saved files and position
mappings use ParchMint's own representation.

## Undo and projection limits

Each undo and redo stack retains at most 256 operations and approximately 64 MiB
of payload, except that the newest operation remains undoable even if it exceeds
the size budget. Entries retain changed paragraphs and omit unchanged prefixes
and suffixes. Undo restores prior paragraphs and reverses the position mapping;
redo applies new paragraphs and the forward mapping.

Snapshots share immutable paragraph data and text. Text edits copy the affected
buffer; mark-only edits keep text and cached counts. Other changes invalidate
paragraph caches. Each history entry's budget includes shared data and estimated
projection storage, counting shared text once per paragraph.

The engine keeps no joined document copy. Selection counts copy only the selected
text, using cached scalar counts to skip preceding paragraphs.

Formatting toggles at a collapsed caret affect subsequent typing. They create a
document revision when text is entered. Without an explicit toggle, inserted text
inherits inline marks from the preceding character (or the first character at
paragraph start). Explicitly clearing a mark takes precedence over this inference.
Inline font commands replace one property over a selection or set a view's typing
font; clearing a property restores paragraph-style inheritance.

Projection runs away from the UI loop. The pending queue has capacity two and
coalesces consecutive incremental offers. Overflow makes the next drain return
one `FullSnapshot` of the newest revision. Saves pin the exact revision they need;
application persistence acknowledges it only after delivery. Engine changes must
preserve stable IDs, anchor mapping, shared undo, deterministic output, and
large-document behavior.

Text replacements accept paragraph-end positions and can merge text paragraphs,
preserving the first paragraph ID and surviving inline marks. Splitting a selected
range removes the selection and creates the paragraph boundary in one undoable
transaction. Internal hyperlinks use `parchmint://document/<32-digit-document-id>`;
the same validation applies to editing, canonical loading, and pasted links.

Captured text attachments can be revalidated with `validate_text_attachment`.
The helper maps their original scalar range through contiguous session revisions,
rejects text changes inside it, and compares only the mapped passage. Edits before
the range move it; insertions at either edge remain outside it. Formatting-only
changes are allowed. A deleted or replaced passage never binds to an identical
copy elsewhere, even after undo. Callers retain the original session identity;
closed or reopened sessions require a new capture. Mapping uses binary search
plus changes since capture, without serializing HTML or joining document text.
