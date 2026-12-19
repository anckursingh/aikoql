# TASK-015 P1-3 milestone — per-row provenance (AIKOQL-002)

**Date:** 16 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the bounded P1-3 slice chosen for this milestone — opt-in per-row
provenance on semantic object rows. A caller asking `provenance: "row"` gets,
on every mapped object row, the row's `source_mapping` (source / physical type /
class) and, when the mapping declares an identity key, its `source_row_id`
(the identity values joined in key order). The existing row-set provenance
block and the default answer are unchanged. Not claimed: the rest of the P1/P2
roadmap (federation/freshness, authoring/versioning, event/upsert semantics,
policy scope/tenant handshake, observability/HA, connectors/CDC, hybrid KG,
interchange, Studio UX).

## RED-first

Before implementation there was no per-row provenance: the `Shape` the
semantic runner threads through object rows had no `per_row_provenance`, and the
`MappingUsed` compiler summary carried no `identity`, so a mapping's declared
key could not be attached to a row. The milestone adds a failing test
(`semantic_query_tests::per_row_provenance_carries_source_mapping_and_row_id`)
that asserts the opt-in fields appear exactly when requested and never by
default, then the implementation, then this doc.

## What changed

- `crates/compiler/src/resolve.rs`
  - `MappingUsed` gains `identity: Vec<String>` (the source's declared key
    columns, in order); `used()` copies it from the mapping.
- `crates/services/api/mcp/src/semantic_query.rs`
  - `Shape` gains `per_row_provenance: bool`.
  - `object_row` appends `source_mapping` and (when the mapping declares an
    identity key and the row has those values) `source_row_id`, only when
    `per_row_provenance` is set and the row is semantic.
- `crates/services/api/mcp/src/tools/query.rs`
  - `tool_aikoql` reads `provenance: "row"` and threads it through
    `semantic_answer` into the `Shape`; other callers pass `false`.
- `crates/services/api/mcp/src/tool_registry.rs`
  - the `aikoql` tool schema declares the `provenance` argument (`enum: ["row"]`).
- `crates/services/api/mcp/src/semantic_query_tests.rs`
  - `per_row_provenance_carries_source_mapping_and_row_id` pins the contract.

## Tests

- `semantic_query_tests::per_row_provenance_carries_source_mapping_and_row_id`
  — passed (plain rows stay bare; `provenance:"row"` adds `source_mapping` and
  `source_row_id` equal to the declared identity value; the row-set provenance
  block is unchanged).
- `semantic_query_tests::` module — 28 passed, 0 failed (no regression across
  canonical names, joins, ordering/grouping, provenance, masking, tenant scope).
- `aikoql-compiler` — all passed, incl. `semantic_resolution` (19) and
  `proptest_planner` (3), pinning the `MappingUsed.identity` addition.

Full test evidence: `docs/evidence/p1-tests.log`.

## Remaining (not claimed)

- P1-1 materialisation/federation/freshness
- P1-2 authoring/review/versioning
- P1-4 event/duplicate/upsert semantics
- P1-5 policy scope/tenant handshake
- P1-6 observability/scale/recovery
- P2 connectors/CDC, hybrid KG, interchange, Studio UX
