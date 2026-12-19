# TASK-015 P1-1 milestone — federated SQL pushdown (SQLite + PostgreSQL)

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** closes the single-table source pushdown/federation slice of P1-1 for `storage: "federated"` mappings against external SQLite and PostgreSQL sources — strictly parameterized, read-only, policy-enforced, bounded, and fail-closed.

## What changed

### Provider SQL pushdown (`crates/providers/{sqlite,postgres}/src/lib.rs`)
- Added `SqliteConnector::query_table_federated` and `PostgresConnector::query_table_federated`:
  - Strict identifier allow-listing against `schema.columns` with double-quote escaping.
  - Parameterized literal binding (`?N` for SQLite, `$N` for PostgreSQL); fails closed on non-finite floats, unsupported `Value` variants, ordering comparisons on `NULL`, and ordering comparisons with `Value::Text` on non-native PostgreSQL columns.
  - Always selects full primary key columns internally so deterministic `KOID`s remain stable and collision-free across projections (including composite PKs), then strips unrequested PK columns before returning.
  - Read-only session/connection (`SQLITE_OPEN_READ_ONLY` / `read_only_session()`), bounded row cap (`fetch_limit = limit + 1`), and accurate `truncated` reporting.

### Federated execution seam (`crates/services/api/mcp/src/sources/federated.rs`, `semantic_query.rs`)
- `extract_pushdown(&plan)` enforces strict monotonic phase ordering (`Scan -> Filter* -> Project? -> Sort? -> Limit?`) and fails closed on any unsupported, out-of-order, or duplicate operator.
- `execute_plan(k, m, &plan, tenant)`:
  - Checks `scan_tenant == tenant` (fail closed on mismatch).
  - Enforces `k.refuse_hidden_plan(...)` before issuing SQL.
  - Computes `k.property_mask(&caller, tenant, &mapping.physical_type)`, stamps `mapping.classification`, and strips masked columns from every returned `KnowledgeObject`.
  - Runs inside `GATE.run(timeout, ...)` using `src.timeout_secs` and `src.import_max_rows`, scrubbing connection secrets from errors via `scrub(&e, &conn)`.
- `semantic_query::run()` routes external `storage: "federated"` mappings (`source != "kernel" && source != "native"`) to `federated::execute_plan`, fails closed on federated joins, and records `execution: "federated"`, `dialect`, `table`, `truncated`, and `row_count` in `provenance.mappings`.
- `semantic_query::explain()` emits `execution: "federated"` and `pushdown_eligible` (plus `pushdown_error` when ineligible).

## Explicit scope boundaries (not claimed)
- Multi-source federated `JOIN`, `Aggregate`, `Traverse`, and non-SQL sources (MongoDB, Neo4j, ClickHouse) fail closed rather than silently copying tables or falling back to materialized execution.

## Evidence
- Test & build log: `docs/evidence/p11-federated-tests.log` (3/3 passed, `aikoql.exe` built exit 0).
- Blind red-team report: `docs/FABRIC-TASK015-P1-1-FEDERATED-RED-TEAM.md` (7/7 findings fixed).
- Live four-database NYC 360 showcase: `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p11.md` / `.json` — **32 passed, 0 failed**.
