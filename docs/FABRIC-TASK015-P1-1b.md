# TASK-015 P1-1b milestone — per-container import freshness (persistence + red-team)

**Date:** 16 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** the P1-1 freshness slice chosen for this milestone — persist a
per-container freshness record on import (run id, truncated flag, imported /
unchanged counts, wall-clock `as_of_ms`), guarded against forgery, and readable
at a deterministic id. Not claimed (next): surfacing freshness in
`describe_class` and the query-provenance block (needs the source-name ↔
mapping-key reconciliation), plus pushdown/federation execution and
schema-drift/deleted-row/cap surfacing.

## RED-first

Before implementation a successful import returned `run_id`/`truncated` to the
caller but persisted nothing, so a later query could not say when a container
was last refreshed or whether it was truncated. The milestone adds tests that
pin the persisted record, then the implementation, then this doc.

## What changed

- `crates/kernel/src/knowledge/governance.rs`
  - `SOURCE_FRESHNESS_TYPE` (`aikoql:source-freshness`) and
    `source_freshness_koid(tenant, source, physical_type)`; the type is added to
    `is_governed_type` so no ordinary write can forge it.
- `crates/kernel/src/transaction/kernel.rs`
  - `Writer::Freshness` + `is_source_freshness` gate the governed write.
  - `Kernel::write_source_freshness` writes (or rewrites in place) the
    deterministic record: admin-only, self-describing `source`/`physical_type`,
    OCC via `expected_version`, so its history is the freshness log.
- `crates/services/api/mcp/src/sources/import.rs`
  - after a successful import, each container that changed (imported > 0) or was
    truncated records freshness; an identical re-import records nothing (so the
    journal still does not move on a no-op), and the import reply reports
    `freshness_recorded`.
- Tests: `import_records_per_container_freshness` (record written, rewritten on
  change, history grows) and `red_team_freshness_refuses_forgery_and_mismatch`
  (non-admin and misnamed records refused).

## Tests

- `sources::import::tests::import_records_per_container_freshness` — passed.
- `sources::import::tests::red_team_freshness_refuses_forgery_and_mismatch` — passed.
- `sources::import::tests` module — 38 passed, 0 failed (no regression; the
  no-op re-import journal invariant is preserved).

Full test evidence: `docs/evidence/p1-1b-tests.log`.

## Remaining (not claimed)

- Surfacing freshness in `describe_class` and query provenance (needs source-name ↔ mapping-key reconciliation).
- Pushdown/federation execution for `federated` containers.
- TTL/watermark for `cached`; explicit schema-drift/deleted-row/cap surfacing.
- P1-2 authoring/review/versioning, P1-4 event/upsert, P1-5 policy/tenant, P1-6 observability/HA, P2 breadth/UX.
