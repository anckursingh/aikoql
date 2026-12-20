# TASK-015 P1-1d milestone — freshness in the query-provenance block

**Date:** 16 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the final P1-1 freshness slice — the row-set provenance block now names
each mapping's recorded import freshness (`run_id`, `truncated`, `imported`/
`unchanged`, `as_of_ms`) when a source import recorded one. Not claimed (next):
pushdown/federation execution, TTL/watermark, schema-drift/deleted-row/cap
surfacing, and P1-2..P2.

## RED-first

Before implementation the provenance block carried `storage` but no `freshness`.
The milestone adds a test that pins the field, then the implementation, then this
doc.

## What changed

- `crates/services/api/mcp/src/semantic_query.rs`
  - `run` gains a `tenant` parameter, threaded to the new
    `enrich_provenance_freshness`, which attaches each `mappings` entry's (and each
    join's `joined` entry's) recorded freshness via the P1-1b read path — only
    when a record exists, never invented.
- Every `run` caller passes its tenant (REST/MCP `aikoql`, `execute_readonly`,
  streams, program execution, skill run, tests) or `None`.
- Test: `a_mapping_freshness_is_named_in_row_set_provenance`.

## Tests

- `a_mapping_freshness_is_named_in_row_set_provenance` — passed.
- `semantic_query_tests::` module — 33 passed, 0 failed (no regression).
- `cargo check -p aikoql` and `cargo fmt --check` — green.

Full test evidence: `docs/evidence/p1-1d-tests.log`.

## Remaining (not claimed)

- Pushdown/federation execution for `federated` containers.
- TTL/watermark for `cached`; schema-drift/deleted-row/cap surfacing.
- P1-2 authoring/review/versioning, P1-4 event/upsert, P1-5 policy/tenant,
  P1-6 observability/HA, P2 breadth/UX.
