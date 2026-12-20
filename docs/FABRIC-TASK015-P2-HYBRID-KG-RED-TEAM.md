# FABRIC-TASK015 — Blind Red-Team Audit of `entity_related_docs`

Independent blind red-team audit executed on `tool_entity_related_docs` and its REST/MCP/authz wiring (`resolve.rs`, `api_rest.rs`, `authz.rs`, `tool_registry.rs`) with zero prior implementation context.

| # | Severity | Finding | Status | Fix |
|---|---|---|---|---|
| 1 | HIGH | Missing `REST_TOOLS` entry bypassed `validate_args` and broke `every_post_route_that_hands_its_body_to_a_tool_is_checked` | **FIXED** | Added `("POST", "/api/v1/sources/entity-related-docs", "entity_related_docs")` to `REST_TOOLS`. Verified by existing test. |
| 2 | HIGH | `scoring: None` ran Jaccard instead of BM25 | **FIXED** | Passed `scoring: Some("bm25")` on both text-only and hybrid paths; reported `mode: "bm25"` / `"hybrid_rrf"`. Also caught and fixed wrong-type BM25 hits via defense-in-depth `doc.metadata.type_name != doc_type` check. |
| 3 | HIGH | Existence-probing side-channel via raw `ACCESS_DENIED: {e}` error text | **FIXED** | Returned uniform `"ACCESS_DENIED: entity is not accessible"` for `NotFound`, `AccessDenied`, and cross-tenant mismatch. Pinned in unit test. |
| 4 | MEDIUM | Unbounded `wait_for_freshness_ms` DoS | **FIXED** | Rejected values outside `0..=5000` in code and JSON schema. |
| 5 | MEDIUM | Unbounded `vector` / `embedding_model` | **FIXED** | Capped `vector.len()` to `4096` and `embedding_model` to `128` printable trimmed chars in code and schema. |
| 6 | MEDIUM | `document_type` accepted `aikoql:*` reserved types and control chars | **FIXED** | Rejected `starts_with("aikoql:")`, whitespace padding, and control chars. |
| 7 | MEDIUM | `fields` accepted untrimmed/control/duplicate entries; schema mismatch | **FIXED** | Enforced trimmed printable unique entries (`1..=8`) in both code and `tool_registry.rs` schema. |
| 8 | MEDIUM | `tenant: None` document scan weaker than `property_mask_strict` | **FIXED** | Added `property_mask_strict` check on `doc_type` (fail-closed) plus per-hit `tenant` & `type_name` verification. |
| 9 | MEDIUM | `index_lag_ms` silently reported `0` when maintainer absent or errored | **FIXED** | Changed to `Option<u64>` (`null` when unavailable/errored). |
| 10 | LOW | Non-`Scored` `RowSet` silently returned empty list | **FIXED** | Returned explicit `INTERNAL` error on non-`RowSet::Scored`. |
| 11 | LOW | `entity_koid` accepts any readable KO (not restricted to `aikoql:canonical`) | **INTENTIONAL** | Supports both raw imported entity rows (e.g. `RestaurantInspection`) and resolved canonical entities. |
