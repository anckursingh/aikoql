# TASK-015 P1-1 — multi-source federated hash Join & exact Aggregate pipeline

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** extends P1-1 federated execution (`storage: "federated"` on external SQLite/PostgreSQL sources) to support multi-source `federated_hash` `JOIN` and `federated_exact` `GROUP BY` / `Aggregate` without importing source tables into the kernel.

## What changed
- **`crates/runtime/src/lib.rs`:** exported `pub fn compare_values(Option<&Value>, Option<&Value>) -> Option<Ordering>` so federated aggregation reuses the exact runtime ordering rules.
- **`crates/kernel/src/transaction/kernel.rs`:** added `property_mask_strict` (unions tenant masks via `mask_in_any_tenant` when `tenant` is `None`, matching `refuse_hidden_plan`) and `authorize_read_object` (enforces kernel ACLs and `Deny` policies for `Action::Read`).
- **`crates/services/api/mcp/src/sources/federated.rs`:**
  - `is_pipeline_eligible`: validates strict monotonic phase order `Scan -> Filter* -> Join? -> Aggregate? -> Project? -> Sort? -> Limit?`.
  - `execute_plan`: now enforces `authorize_read_object` (`Deny`/ACL) and `property_mask_strict` (no unscoped-tenant mask bypass).
  - `execute_pipeline`:
    - Runs `refuse_hidden_plan` on the full plan before fetching any side.
    - Executes left and federated right/`also` sides via parameterized SQL pushdown, failing closed if any join/aggregate side is `truncated`.
    - Performs exact hash join (`INNER` / `LEFT`, `NULL` and `NaN` never match, `-0.0` normalizes to `0.0`).
    - Computes exact `GROUP BY` + `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` (`i128` overflow-checked `SUM`, strict `compare_values` error on mixed/incomparable `MIN`/`MAX`).
    - Runs `Sort` and `Limit` before `Project`, and respects `Project { fields: ["*"] }`.
    - Carries `left_truncated` accurately on single-table pushdown provenance.
- **`crates/services/api/mcp/src/semantic_query.rs`:**
  - Routes external `storage: "federated"` plans through `execute_pipeline`.
  - Fails closed when a materialized left source joins a federated right source (in both `run()` and `explain()`).
  - Tracks `mapping_idx` separately from `plan_idx` for provenance updates and matches right-side provenance on `(source, physical_type)`.
  - Emits `join_execution: "federated_hash"`, `aggregate_execution: "federated_exact"`, and `federated_mode` in `explain()`.

## Evidence
- Test & build log: `docs/evidence/p11-federated-join-tests.log` (5/5 passed, `aikoql.exe` built exit 0).
- Blind red-team report: `docs/FABRIC-TASK015-P1-1-FEDERATED-JOIN-AGG-RED-TEAM.md` (12/12 findings fixed).
- Live four-database NYC 360 showcase: `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p11-join.md` / `.json` — **32 passed, 0 failed**.
