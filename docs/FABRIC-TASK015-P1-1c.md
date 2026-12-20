# TASK-015 P1-1c milestone — freshness surfaced in `describe_class`

**Date:** 16 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the P1-1 freshness-surfacing slice — `describe_class` now attaches each
mapping's recorded import freshness (run id, truncated, imported/unchanged,
`as_of_ms`) when a source import recorded one. Not claimed (next): surfacing
freshness in the query-provenance block, pushdown/federation execution,
TTL/watermark, schema-drift/deleted-row/cap surfacing.

## RED-first

Before implementation the freshness record (P1-1b) was persisted but nothing read
it: `describe_class` returned mappings with no `freshness`. The milestone adds a
test that pins the attached field, then the implementation, then this doc.

## What changed

- `crates/services/api/mcp/src/sources/import.rs`
  - `container_freshness(k, subject, source, physical_type)` reads the governed
    freshness record at its deterministic id and returns it as JSON (values via
    `value_to_json`, never the raw kernel `Value` enum).
- `crates/services/api/mcp/src/tools/agent_knowledge.rs`
  - `tool_describe_class` enriches each mapping with its `freshness` when a record
    exists; no record ⇒ no field (never invented).
- Test: `describe_class_attaches_recorded_import_freshness` pins the run id,
  truncated flag and counts.

## Tests

- `describe_class_attaches_recorded_import_freshness` — passed.
- `ontology_context_tests` module — 6 passed, 0 failed (no regression).
- `cargo fmt --check` — green.

Full test evidence: `docs/evidence/p1-1c-tests.log`.

## Remaining (not claimed)

- Surfacing freshness in the query-provenance block (next; needs the caller
  tenant threaded into `row_set_provenance`).
- Pushdown/federation execution for `federated` containers.
- TTL/watermark for `cached`; schema-drift/deleted-row/cap surfacing.
- P1-2 authoring/review/versioning, P1-4 event/upsert, P1-5 policy/tenant,
  P1-6 observability/HA, P2 breadth/UX.
