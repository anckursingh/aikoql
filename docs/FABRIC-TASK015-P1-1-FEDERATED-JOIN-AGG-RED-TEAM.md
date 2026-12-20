# TASK-015 P1-1 federated Join & Aggregate blind red-team report

**Date:** 19 December 2026
**Auditor:** independent read-only `research` subagent (`b539ae60-c608-4560-a5d4-fa00607e27a8`), zero prior context about the implementation.
**Summary:** 12 findings (1 P0, 10 P1, 1 P2) — **12/12 fixed**.

| # | Severity | Area | Finding | Disposition |
|---|---|---|---|---|
| 1 | P0 | `federated.rs`, `runtime/src/lib.rs` | `aikoql_runtime::compare_values` private & wrong signature | **Fixed** — made `pub fn compare_values`, passed `Option<&Value>`, errored on `None` |
| 2 | P1 | `federated.rs`, `kernel.rs` | `Deny` rules / read ACLs never checked on federated left or right sides | **Fixed** — added `Kernel::authorize_read_object` and enforced per row |
| 3 | P1 | `federated.rs`, `kernel.rs` | `PropertyMask` bypassed when `tenant` is `None` | **Fixed** — added `Kernel::property_mask_strict` using `mask_in_any_tenant` |
| 4 | P1 | `federated.rs`, `semantic_query.rs` | Silent `truncated: false` on single-table federated pushdown | **Fixed** — added `left_truncated` to `FederatedPipelineOutcome` and propagated to provenance |
| 5 | P1 | `semantic_query.rs` | Materialized-left `JOIN` federated-right silently scanned empty kernel table | **Fixed** — fails closed in both `run()` and `explain()` |
| 6 | P1 | `federated.rs` | `Project { fields: ["*"] }` wiped every property | **Fixed** — guards both `Project` blocks with `!fields.iter().any(\|f\| f == "*")` |
| 7 | P1 | `federated.rs` | `Sort` ran after `Project` (no-op on non-projected sort key) | **Fixed** — runs `Sort` and `Limit` before `Project` |
| 8 | P1 | `federated.rs` | `SUM` silently saturated on `i64` overflow | **Fixed** — accumulates in `i128` and errors on `i64::try_from` overflow; pinned by `red_team_federated_agg_overflow_nan_and_mixed_types` |
| 9 | P1 | `federated.rs` | `MIN`/`MAX` silently ignored incomparable/mixed types | **Fixed** — returns `Err` when `compare_values` returns `None`; pinned by `red_team_federated_agg_overflow_nan_and_mixed_types` |
| 10 | P1 | `federated.rs` | `value_key` mishandled `Float(-0.0)` and `Float(NaN)` | **Fixed** — normalizes `-0.0` → `0.0` and skips `NaN`/`Null`; pinned by `red_team_federated_agg_overflow_nan_and_mixed_types` |
| 11 | P1 | `semantic_query.rs` | `provenance.mappings[plan_idx]` index mismatch on mixed mapped/unmapped plans | **Fixed** — tracks separate `mapping_idx` |
| 12 | P2 | `semantic_query.rs` | Right-side provenance matched only `physical_type` | **Fixed** — matches `(source, physical_type)` |
