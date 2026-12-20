# TASK-015 P1-4a milestone — event/duplicate semantics (`allow_duplicates`)

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the first slice of P1-4 event/upsert semantics. A mapping can now
declare `allow_duplicates: true` to say its container holds events — two rows
with the same content identity are distinct occurrences and import as separate
objects, instead of being refused.

## What changed

- `crates/kernel/src/knowledge/ontology.rs`
  - `MappingEntry.allow_duplicates: bool` (default false), decoded (strict
    boolean), encoded, and round-tripped.
- `crates/services/api/mcp/src/sources/import.rs`
  - a keyless container with duplicate content: `allow_duplicates=true` assigns
    each duplicate a deterministic surrogate occurrence id (content hash +
    occurrence index) and imports every occurrence; the default keeps the
    existing loud refusal (never silently collapse).

## Honest note on the data path

The SQLite provider (and the other row providers) already assign an occurrence
suffix to identical keyless rows, so an event table's identical rows import as
distinct objects before the import layer's refusal is ever reached.
`allow_duplicates` is therefore a **declaration** (the steward says "this
container holds events") plus a **safety net** for a provider that returns raw
content-hash ids without an occurrence suffix — where the import layer would
otherwise refuse the whole container.

## Semantics

- `allow_duplicates` only changes the **keyless** path. A keyed container whose
  identity key repeats is still refused loudly (two rows with the same key are
  ambiguous entities, not two events).
- Duplicate identities are never silently collapsed: they are either refused
  (default, at the import layer) or imported as distinct events.

## Tests

- `allow_duplicates_round_trips_and_defaults_false` (kernel).
- `identical_keyless_rows_import_as_distinct_events` (import, end-to-end).
- `occurrence_ids_assigns_distinct_surrogate_ids` (import, the safety net).

## Remaining (not claimed)

- `deduplicated`/`rejected` counts and idempotent re-import pruning for events;
  P1-4's link/relink idempotency report; source pushdown/federation; P1-2, P1-5,
  P1-6, P2.
