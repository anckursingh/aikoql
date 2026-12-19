# TASK-015 P1-1 milestone — per-container storage mode (storage contract)

**Date:** 16 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the bounded P1-1 slice chosen for this milestone — the per-container
`storage` mode of the ontology mapping (`materialized` | `federated` | `cached`,
default `materialized`), surfaced in `describe_class` and in the row-set
provenance block. Not claimed: the source pushdown/federation execution path,
per-container `freshness` (`as_of`, import run id, lag, truncation/cap), and
explicit source-change/schema-drift/deleted-row handling.

## RED-first

Before implementation `MappingEntry` had no `storage`: `describe_class` did not
report it and the row-set provenance block did not name it. The milestone adds
tests that pin the new behaviour, then the implementation, then this doc.

## What changed

- `crates/kernel/src/knowledge/ontology.rs`
  - `MappingEntry` gains `storage: String` (empty = the `materialized` default).
  - `MappingEntry::storage()` returns the effective mode.
  - `from_property_map` parses `storage` and refuses any value other than
    `materialized`, `federated` or `cached` (never silently coerced).
  - `to_property_map` writes `storage` only when non-default, so stored
    ontologies round-trip byte-stably.
  - `MAPPING_KEYS` admits `storage`.
- `crates/compiler/src/resolve.rs`
  - `MappingUsed` gains `storage`; `used()` copies the effective mode.
- `crates/services/api/mcp/src/semantic_query.rs`
  - `mapping_json` names `storage` in the row-set provenance and explain blocks.
- `crates/services/api/mcp/src/tools/agent_knowledge.rs`
  - `describe_class_json` names each mapping's `storage`.
- Tests pin the parse/default/round-trip/reject behaviour, the provenance
  surfacing, and the `describe_class` surfacing.

## Tests

- `knowledge::ontology::tests::a_mapping_storage_mode_defaults_materialized_and_round_trips` — passed.
- `semantic_query_tests::a_mapping_storage_mode_is_named_in_row_set_provenance` — passed.
- `tools::agent_knowledge::ontology_context_tests::describe_class_reports_properties_identity_and_relationships` — passed (now pins `storage:"cached"`).
- `semantic_query_tests::` module — 29 passed, 0 failed (no regression).

Full test evidence: `docs/evidence/p1-1-tests.log`.

## Remaining (not claimed)

- Source pushdown/federation execution for `federated` containers.
- Per-container `freshness`: `as_of`, last import/run id, lag, truncation/cap.
- Explicit source-change/schema-drift/deleted-row/cap-cut-off handling.
- P1-2 authoring/review/versioning, P1-4 event/upsert, P1-5 policy/tenant,
  P1-6 observability/HA, P2 breadth/UX.
