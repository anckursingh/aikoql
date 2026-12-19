# TASK-015 P1-1e milestone — freshness dedup + end-to-end fabric verification

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** close the "how do we know it works" loop for P1-1 freshness — run the
fabric's real integration test (probe + multi-DB showcase) against the binary,
fix the bug it surfaced, and pin the behaviour in both the Rust suite and the
fabric showcase.

## RED-first / real-world reproduction

The real acceptance test is the fabric `aikoql-probe` (dials the binary over MCP
stdio) and `scripts/showcase-multi-db-nyc360.ps1` (four real PostgreSQL databases,
runtime registration, import, cross-DB joins). Running the showcase with a
freshness assertion added exposed a real bug: the import response's
`freshness_recorded` listed every container **twice**, because the freshness loop
iterated `imported.keys().chain(unchanged.keys())` while both maps hold the same
container keys.

## What changed

- `crates/services/api/mcp/src/sources/import.rs`
  - the per-container freshness loop now deduplicates via a `HashSet`, so one
    import records one freshness entry per container (no duplicate write, no
    spurious journal/history version bump).
  - regression assertion in `import_records_per_container_freshness`:
    `freshness_recorded == ["crm:items"]`.
- `scripts/showcase-multi-db-nyc360.ps1` (fabric repo)
  - captures `freshness_recorded`/`truncated` per import and adds the check
    `aikoql_import_freshness_recorded_and_surfaced`, which also calls
    `describe_class(RestaurantInspection)` and asserts the mapping carries
    `freshness.run_id`.

## Tests / evidence

- `cargo test -p aikoql --bin aikoql sources::import::tests` — 38 passed, 0 failed.
- `aikoql-probe` against the built binary — 17 pass, 0 fail, 0 gap, 2 note.
- `showcase-multi-db-nyc360.ps1 -Fresh` — 29 passed, 0 failed (includes the new
  freshness check).

Evidence: `docs/evidence/p1-1e-tests.log`; showcase JSON/MD under
`docs/evidence/multi-db-nyc360-p11d.*`.

## Remaining (not claimed)

- TTL/watermark for `cached`; schema-drift preview; source pushdown/federation.
- P1-2 authoring/review/versioning; P1-4 event/upsert; P1-5 policy/tenant;
  P1-6 observability/HA; P2 breadth/UX.
