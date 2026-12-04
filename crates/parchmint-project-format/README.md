# `parchmint-project-format`

**Purpose:** Encode project values deterministically and decode validated project
files. A value's standard byte representation is its *canonical form*.

## Project resources

```text
project.toml
styles.css
dictionary.txt
manuscript/**/*.html
lore/**/*.html
research/**/*.html
unfiled/**/*.html
annotations/<document-id>.json
.parchmint/format-version
```

`project.toml` lists project identity, hierarchy and order, titles, Synopsis,
metadata values and field definitions, style semantics, export settings,
word-count summaries, deletion tombstones, resource paths, and the fixed `en-US`
language. The manifest determines which files belong to the project. Unfiled documents use
the same format and persistence paths as other documents until the author places them.

Each document body is read and written with its annotation sidecar. Open editor
sessions own editable text and comments. History, recovery, caches, and workspace
layout are separate from canonical resources; see
[data locations](../../docs/architecture/architecture.md#data-locations-and-ownership).

## Interface

`CanonicalCodec` detects formats, decodes resources, and encodes canonical bytes.
`ProjectFormatCodec` implements the current v1 format and assembles domain
projects and persistence revision lists. Its concrete methods decode manifests,
styles, dictionaries, and saved revisions, and encode complete domain projects.
`CanonicalManifest::authored_eq` compares authored values while excluding revision
counters and recovery bookkeeping, for History duplicate detection.
See [lib.rs](src/lib.rs).

[contracts](../parchmint-contracts/README.md) defines annotation JSON records.
This crate owns HTML, TOML, CSS, and text parsing, sanitization, validation,
encoding, and hashing.

## Three-way project comparison

`ProjectFormatCodec::plan_merge` accepts the canonical resources of a common
ancestor and two checkpoints from the same structured project. Callers establish
project identity and ancestry before calling the codec. The planner compares
authored values by stable IDs and regenerates paths and persistence summaries.
Competing chapter edits are reviewed with their annotations. A text edit can
combine with changed notes when the carried anchors still match a unique range
and context. Ambiguous order, deletion versus editing, and competing research
originals also produce review choices.

`ProjectMergePlan::resolve` validates choices and re-encodes the complete
result. Plain-paragraph chapters without annotations also support edited
combined text. A resume flow should compare each persisted conflict key and
input fingerprint to the current review before reusing its choice. The caller
owns checkpoint storage, transferring originals, and applying the result
through the project save transaction.

`CanonicalAnnotations::validate_ranges_in` verifies live note ranges against
the chapter when its canonical markup maps directly to editor offsets.

## Encoding rules

- Text uses UTF-8 and LF. Record, attribute, whitespace, escaping, ID, and
  dictionary ordering is stable.
- Equivalent values encode identically. Re-encoding canonical content leaves its
  bytes unchanged.
- HTML accepts supported semantic blocks and marks, including validated
  `data-alignment` and `data-line-spacing` paragraph overrides. Scripts, event handlers,
  remote embeds, arbitrary inline styles, and unsafe links are rejected.
- Resource paths are relative; traversal, case collisions, and
  Unicode-normalization collisions are rejected.
- Invalid input and unknown newer formats fail without modifying project files.

The path pattern `research/originals/<32-lowercase-hex-id>.bin` is reserved for
opaque source resources. Its identity is independent of the source filename, and
its bytes are encoded and decoded without normalization. Manifest entries carry
the associated document, provenance, byte length, and SHA-256 hash; whole-project
decoding and desktop project opening reject missing, altered, or unlisted
originals. The desktop Research workflow creates these resources through an
ordinary atomic project save.

Document decoding also derives rendered word counts for persistence and UI
summaries. Markup, attributes, and empty paragraphs do not count as prose;
adjacent blocks retain word boundaries.

Internal links use `parchmint://document/<32-digit-document-id>` and remain valid
when the target moves or is renamed. Annotation text permits tabs and newlines,
including quoted selections and their context; other control characters are rejected.
