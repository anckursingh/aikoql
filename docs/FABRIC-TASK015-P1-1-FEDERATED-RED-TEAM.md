# TASK-015 P1-1 federated SQL pushdown blind red-team report

**Date:** 19 December 2026
**Auditor:** independent read-only `research` subagent (`cde10815-abbb-44c8-8970-8dee42b3ffd7`), zero prior context about the implementation.

| # | Severity | Area | Finding | Disposition |
|---|---|---|---|---|
| 1 | P0 | `semantic_query.rs`, `federated.rs` | Bypassed `refuse_hidden_plan`, `PropertyMask`, and `classification` | **Fixed** — calls `k.refuse_hidden_plan`, applies `k.property_mask`, and stamps `mapping.classification` |
| 2 | P0 | `sqlite`, `postgres`, `federated.rs` | `ColumnSchema` typo & outdated `IrOp::Scan`/`Traverse`/`IrPlan` test literals | **Fixed** — switched to `ColumnInfo` and updated test literals |
| 3 | P1 | `federated.rs` | `extract_pushdown` silently reordered operators and overwrote repeated `Project`/`Sort`/`Limit` | **Fixed** — monotonic phase state machine (`0..=4`), rejects out-of-order and duplicate ops |
| 4 | P1 | `sqlite`, `postgres` | `Project` omitting PK columns corrupted `KOID` (composite partial-PK collision) | **Fixed** — always selects full PK columns internally, computes `KOID`, then strips unrequested PK columns |
| 5 | P1 | `postgres` | `Value::Text` predicate cast `{col}::text` broke ordering semantics on non-native types | **Fixed** — fails closed on ordering comparisons (`<`, `<=`, `>`, `>=`) with `Value::Text` against non-native columns |
| 6 | P2 | `semantic_query.rs`, `federated.rs` | Tenant mismatch possible between `run`'s `tenant` and `IrOp::Scan.tenant` | **Fixed** — fails closed when `pd.scan_tenant.as_deref() != tenant` |
| 7 | P2 | `semantic_query.rs` | `explain()` claimed `"pushed_down": true` without verifying SQL source kind | **Fixed** — emits `"pushdown_eligible"` instead of claiming live pushdown before execution |
