# `parchmint-history-git2`

**Purpose:** Implement [HistoryStore](../parchmint-history-api/README.md) with
vendored libgit2. Local History works offline. Connected projects use the
bundled Git HTTPS transport to exchange saved checkpoints with GitHub.

## Interface

`Git2HistoryStore::new` accepts a validated `NativeProjectRoot`.
See [lib.rs](src/lib.rs) for methods and [Cargo.toml](Cargo.toml) for pinned
`git2`, vendored libgit2, and static-zlib dependencies. The desktop verifies
the private repository ID and gives `HistoryRemote` its HTTPS URL and an
in-memory credential for the transfer. The installed application needs no Git
executable. Tests use disposable bare repositories.

Repositories open per operation because `git2::Repository` is not `Sync`.
A process-wide gate serializes all stores targeting the same project root.
Callers receive ParchMint IDs and errors.

## Storage and failure handling

The project root is the Git repository root, with one app-managed `main` branch.
Checkpointing stages only saved project files, normalizes line endings, commits,
verifies objects, and records the save intent's checkpoint ID. Automatic line-ending
conversion, executable-mode tracking, and symlink tracking are disabled. Absolute,
escaping, and unexpected paths are rejected.

The reserved `research/originals/<32-lowercase-hex-id>.bin` resource path is
opaque: History hashes, checkpoints, and restores those bytes without line-ending
conversion. The Research workflow uses these files for saved original sources.

Ordinary saves reuse the latest checkpoint when authored resources are unchanged.
Manifest revision counters and recovery bookkeeping do not create new versions;
current files still retain that bookkeeping. Listing also omits older consecutive
versions with only bookkeeping changes without rewriting stored commits. Named
snapshots use empty commits when needed. Restore reads a checkpoint
without moving `main`; the normal save path writes the restoration. History
listing reads only the requested page and returns a continuation cursor.

Only the project lock owner can recover a stale Git lock. Invalid objects return
a History error without changing current files. Maintenance pauses for active
work, verifies new packs before removing equivalent loose objects, and keeps
every commit reachable from retained History.

## Connected projects

An immutable project identity tag claims an empty remote before publication to
main, the first branch. Ordinary pushes advance main by fast-forward. Divergent drafts gain
recovery refs that another computer can discover before resolution. A combined
checkpoint has the published draft as its first parent and the independent
draft as its second. Once published main contains both originals, their
recovery refs can be removed. Opening a fresh copy fetches reachable objects,
validates the project data, and materializes the selected checkpoint in staging.
[Transport implementation](src/sync.rs) · [Remote recovery tests](src/sync_tests.rs)
