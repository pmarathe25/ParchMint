# `parchmint-preferences`

**Purpose:** Store application-wide appearance, interface zoom, global dictionary, recent
projects, and shared settings. These preferences stay outside project files,
undo, recovery, History, and export styles.

## Interface

`PreferenceStore` loads and saves revisioned preferences.
`PreferenceCoordinator` implements `PreferenceService` and serializes changes
process-wide. `AppearanceController` implements `AppearanceService` and publishes
numbered `ThemeSnapshot` values. See [lib.rs](src/lib.rs).

## Preference writes

The coordinator checks the expected revision, applies one `PreferenceCommand`,
and calls `compare_and_save` to reject stale file revisions. The store writes a
versioned, deterministic temporary file, flushes it, and replaces the old file.
The first write creates missing configuration directories; loading defaults does not.
Only a durable replacement updates the in-memory snapshot and publishes
`PreferenceChange`.

An unreadable file is preserved and returned as a typed error. A failed save
leaves both durable and in-memory preferences unchanged and publishes no change.
Global dictionary updates use the same coordinator; spelling reloads words from
the preference store.

Assistant provider, endpoint, model, authentication, local budget, reset day,
and opaque credential reference are application preferences. API keys are not
preference values or project resources.
Compatible-provider streaming is opt-in because support varies by endpoint;
older settings default to complete responses.
Ask and Research can each store an optional complete system prompt override.
Absent overrides use the shipped default; empty strings and whitespace are
preserved exactly. Each override is limited to 32 KiB of UTF-8 text. Loading or
saving larger values reports an error without truncating or replacing the file.

## Appearance events

An explicit System, Light, or Dark choice uses the expected preference revision.
After saving, the controller publishes the resolved Light or Dark theme. Failed
or stale writes leave the active theme unchanged.

In System mode, an OS appearance event publishes a new snapshot only if the
resolved theme changes; it does not rewrite preferences. Each UI frame uses one
complete immutable theme snapshot, applied across open windows and mapped to
[design-system](../parchmint-design-system/README.md) tokens.


Interface zoom defaults to 100% and is bounded to 75–150%. It scales the native
view, never document styles or exports. Older preference files default to 100%.

Keyboard bindings store overrides by stable command ID. An absent entry uses the
catalog default; a null entry disables it. The coordinator and native store reject
unknown commands, invalid combinations, and conflicting effective bindings before
saving. Older preference files default to an empty override map.
