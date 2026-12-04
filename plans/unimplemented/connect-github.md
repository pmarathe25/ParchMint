# Connect GitHub

Proposed November 20, 2026. A writer connects a project to a private GitHub
repository, waits for **Synced** on one computer, then opens the same novel on
another. A replacement computer can recover the published project and its
History. If two computers edit offline, both drafts must remain recoverable
before, during, and after conflict resolution.

**Implementation status.** The desktop workflow is implemented. The bare-remote
recovery test passes for both publication orders and both resolution choices.
The desktop driver recovers each draft into an independent copy, resumes an
edited resolution after restart, and restores each original through History.
The November 20 Windows live check used the desktop's device sign-in and a
disposable private GitHub repository. Independent ParchMint profiles opened
the published project, saved conflicting edits, recovered each original into
a separate copy, and restored both through History after resolution. Each
recovered chapter matched its original canonical HTML. The published merge
had both original checkpoints as parents.

A separate explicit sync stayed responsive during a stalled GitHub API request
and offered retry after timeout. A stall inside the bundled Git transfer itself
still needs a transport-level test. Applying an already fetched fast-forward
completes locally. [User guide](../../docs/user-guide.md#sync-a-project-with-github) ·
[App setup](../../crates/parchmint-desktop/README.md#connect-github-configuration)

## What gets backed up

Use one private repository per project. Push the existing History checkpoints,
including the outline, manuscript, lore, research originals, annotations,
project dictionary, styles, export settings, deletion tombstones, and milestones.
Show the scope when connecting. Application settings, credentials, workspace
layout, caches, unsaved recovery records, and assistant conversations and drafts
stay on the device. Local save and recovery continue to work offline. Disconnect
stops transfers and preserves the local project and remote repository.
[Data ownership](../../docs/architecture/architecture.md#data-locations-and-ownership)

## Implementation sequence

### 1. Make History able to preserve two originals

- Extend the History contract with a combined checkpoint and two inspectable
  parents. Use the published main tip as first parent and the other draft as
  second parent. Create this checkpoint even when its tree equals one parent.
  Existing single-parent histories remain readable.
- Replace the current rejection of merge commits in `parent_oid`. Audit
  pagination, duplicate suppression, per-document filtering, save-intent
  lookup, restore, integrity checks and pack maintenance. The main timeline
  may show one combined entry, but **View originals** must open and restore
  either parent by identity, including one containing a deletion. A milestone
  on either side must remain discoverable.
- Keep full Git object IDs inside the Git adapter for ancestry, ref updates
  and retry checks. Expose opaque identifiers across crate boundaries.
  Test single-parent and two-parent histories before enabling network writes.
  [History contract](../../crates/parchmint-history-api/README.md) ·
  [Git implementation](../../crates/parchmint-history-git2/src/lib.rs)

### 2. Connect a private repository and open it on a second computer

- Add **Connect GitHub** and **Open from GitHub** to the project menu. Support
  creating a private repository, selecting an empty private repository, and
  reopening a recognized project. Bind to GitHub repository ID and ParchMint
  project ID. An unrelated populated repository, mismatched project ID, or
  unrelated History requires a different destination or opening a separate
  copy. Preserve both repositories on a mismatch.
- Prototype a GitHub App with browser device authorization and selected
  repository access. Verify create-private, grant-access, list, clone, fetch,
  push, and reauthorization against a disposable personal account repository.
  Request Contents access for Git and the minimum permission for creation.
  If creation needs additional consent, provide a browser creation path and
  return to the repository picker. Keep account tokens in the platform
  credential store. Ship only public client configuration. Verify the destination
  is still private before publication and pause on access or visibility changes.
  [GitHub authorization](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app) ·
  [GitHub permissions](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app) ·
  [Platform credential contract](../../crates/parchmint-platform-api/README.md)
- Enable HTTPS in the bundled Git implementation, which currently disables
  remote transports. Keep GitHub account/repository discovery separate from
  Git object transfer. Add a session-scoped sync service to the desktop and
  UI contracts. Fetch into temporary refs, validate project identity, format,
  paths, checkpoint metadata and resource integrity before materializing files.
  On first open, validate in a staging location before exposing the new project.

### 3. Implement routine handoff and durable backup

- Queue completed checkpoints after local save acknowledgement. Coalesce
  transfers to the latest descendant and retain intervening commits. Use
  ordinary Git fetch/push negotiation and pack transfer. An unchanged research
  attachment already shared by both peers should consume no object payload.
- Fetch on open, resume, reconnect, and explicit sync. Compare ancestry. Equal
  tips need no transfer. A local descendant can be pushed with a fast-forward
  update. A remote descendant can be adopted after locally dirty work has been
  checkpointed and ancestry checked again. A shared ancestor with independent
  changes enters the conflict flow below. Handle a rejected push by fetching
  again. All publications to main must be fast-forwards.
- Serialize adoption with the project save coordinator and its write lease.
  Capture editor revisions, then recheck them at apply time. Stage and validate
  the complete snapshot. Persist an intent with expected and target tips before
  replacing files or advancing local main. On restart reconcile file writes,
  refs and the intent idempotently, preserving existing editor recovery. A
  fast-forward adopts the exact incoming commit. Reopening must not generate
  duplicate checkpoints or overwrite edits made during a fetch.
  [Save coordinator](../../crates/parchmint-save/README.md) ·
  [Filesystem transaction](../../crates/parchmint-project-fs/README.md)
- Persist pending transfers by local copy, project and repository. Derive
  **Saved on this device**, **Syncing**, and **Synced** from the local save
  receipt and confirmed remote tip. A close with an outstanding upload shows
  that the other computer may still see an older version. Retry on next
  launch. Preserve local saves when offline, credentials expire, or GitHub
  rejects a write.

### 4. Resolve divergence in project terms

1. Pin the common base and both tips under durable local refs. Persist review
   inputs and choices in local application data before presenting a review.
   Back up each divergent tip under an immutable, discoverable recovery branch
   keyed by project and full commit ID. Acknowledge **Both drafts backed up**
   only after confirming both exact tips are reachable on the remote. A lost
   response triggers a ref check and safe retry. **Open from GitHub** must
   discover unresolved drafts even when both original devices are unavailable.
2. Perform a three-way comparison of decoded project values using stable
   document, group and field IDs. Compare authored fields and regenerate
   derived summaries, revision bookkeeping and canonical paths when encoding.
   Validate the complete proposed tree, references, document/annotation pairs
   and attachment hashes. Route any ambiguous or invalid combination to review.
   [Project format](../../crates/parchmint-project-format/README.md)
3. Apply the following rules to changes relative to the base.

   | Changes on the two devices | Result |
   | --- | --- |
   | Only one changed a value, or both produced the same value | Accept the changed value once. |
   | Different documents, or independent fields on one document | Keep both. A rename on one side and prose edit on the other follow the same document ID. |
   | Both independently changed a chapter's prose or formatting | Review the rendered chapter, including its comments. V1 treats the document body as one unit even when edited paragraphs differ. |
   | One edited text and the other edited annotations | Combine only when each affected anchor can be verified unambiguously against the result. Otherwise review text and notes together. |
   | Deletion versus edits to the item or its descendants | Show the deletion and the edited version. Offer to keep the item or accept its deletion. Preserve its original ID on retention. |
   | Competing title, metadata, move or sibling order | Review the affected field or outline placement. Combine independent moves only when the final hierarchy and ordering are unambiguous and valid. |
   | Different replacements for the same research original | Review the source and its metadata together. Preserve the exact bytes of both originals in History. |

4. Show **Review changes** with the affected items. Label each side by device
   and checkpoint, show changes from the common base, and offer either version
   or an edited combined result where supported. Persist manual edits and
   decisions against their exact inputs. **Decide later** leaves the project
   writable and resumes after restart. Recheck the working revisions and remote
   tip before applying. If either advanced, back up the new tip, recompute the
   comparison and carry forward choices only for unchanged inputs.
5. Apply the validated result through the save transaction and publish its
   two-parent checkpoint. Keep recovery branches until the confirmed remote
   main contains their tips. Group outstanding tips by ancestry on clean-device
   recovery so descendants supersede older pending tips. A crash during cleanup
   must leave redundant recovery refs harmless. Preserve all original commits
   through the merged ancestry. When a newer writer wins a push race, retain
   the completed resolution locally and reconcile against the newer remote tip.

## Release gate: recover both drafts from the remote

Run the production codec, Git adapter and save coordinator against a temporary
bare remote and independent desktop profiles A, B and C. Use controlled
connectivity and completion order. Build the expected snapshots from each
device's saved checkpoint **before** reconciliation. Retain expected values in
the test harness only. C receives just the remote and a fresh application-data
directory.

1. Seed a shared checkpoint with a formatted chapter, anchored comment, sibling
   chapter and binary research original. Disconnect A and B. Delete the chapter
   on A. On B rewrite it with distinctive prose, formatting and a changed
   comment. Record each tip and canonical resource map, including A's tombstone
   and B's document and annotation bytes.
2. Reconnect and force divergence. Exercise both publication orders. Interrupt
   a recovery push before confirmation, restart and retry. Assert backup status
   remains pending until both tips can be fetched. Interrupt review after a
   saved choice and verify that the same inputs and choice reopen.
3. **Before resolution**, take A and B offline. From C, discover the pending
   drafts through **Open from GitHub**. Inspect and recover each into an isolated
   project copy. Compare every checkpoint path and byte to its recorded map.
   Reopen each materialized project through the app and assert authored state:
   A has the deletion and its tombstone, B has its rewritten text, formatting
   and correctly anchored comment, and both retain the exact research original.
   No original device, cache or reflog may supply missing data.
4. Resolve from C. Run once choosing deletion and once retaining the rewrite.
   Assert the published checkpoint has the two expected parents and the selected
   result. Run maintenance and eligible recovery-branch cleanup, then open
   the remote from another empty profile. Use **History → View originals** to
   recover each parent and repeat the byte and reopen checks. Restoring either
   draft creates a new checkpoint and keeps the resolved version recoverable.

## Additional verification

| Layer | Required evidence |
| --- | --- |
| History and merge contracts | Cover each rule in the table, pagination across merges, both parents' milestones, repeated saves with identical authored content, and a combined tree equal to one parent. Every automatic result decodes and validates. |
| Races and recovery | Inject local typing during fetch and review, a third-device push before publication, a dropped push acknowledgement and a crash between file replacement and ref update. Verify no lost edits, repeated resolution, or false **Synced**. |
| Transfer and account | Instrument a negotiated transport. A one-chapter edit reuses the shared large binary. A repeat sync sends no project objects. Exercise offline close/reopen, cancellation, token expiry, revoked access, private repository selection and disconnect. Inspect remote trees and diagnostics for excluded data and credentials. |
| Desktop workflows | Run the UI driver for connect, clean handoff, offline divergence, decide later, restart, compare and restore. Run the native review procedure with disposable profiles and a private GitHub test repository to verify real authorization, HTTPS transfer, status text and clean-machine restore. Record any specific platform blocker. |

Run focused tests as each step lands, then the workspace checks using the
pinned toolchain and locked Cargo commands with one compilation job at a time.
Document the shipped workflow, backup scope and recovery procedure in the user
guide after the release gate passes.
[UI driver](../../tests/parchmint-ui-driver/README.md) ·
[Native review](../../tests/parchmint-ui-driver/USABILITY.md#launch-and-use-the-native-application) ·
[Workspace checks](../../README.md#development)
