# FABRIC-TASK015 — P2 Hybrid Knowledge Graph Retrieval (`entity_related_docs`)

## Scope
Bridges structured entity Knowledge Objects (imported rows or canonical entities) to unstructured/document Knowledge Objects via BM25 text search and optional vector ANN + RRF fusion:

- **Tool & Route:** MCP `entity_related_docs` / REST `POST /api/v1/sources/entity-related-docs`
- **Implementation:** `crates/services/api/mcp/src/sources/resolve.rs::tool_entity_related_docs`
- **Wiring:** `api_rest.rs` (including `REST_TOOLS` for shared `validate_args` enforcement), `authz.rs` (`READ_TOOLS`), `tool_registry.rs`
- **Security & provenance guarantees:**
  - Executes strictly as the caller's `Subject` (never internal admin).
  - Returns an opaque `ACCESS_DENIED: entity is not accessible` for nonexistent, ACL-denied, and cross-tenant KOIDs (zero existence oracle).
  - Checks `property_mask_strict` on both the source entity (never injecting masked field names or values into the query) and the target `document_type`.
  - Verifies `doc.metadata.tenant == caller.tenant` and `doc.metadata.type_name == document_type` on every returned hit.
  - Reports honest `index_lag_ms: Option<u64>` (`null` when maintainer unavailable/errored), `provenance` (`entity_koid`, `matched_via_fields`, `retrieval_mode`), and `provenance_boundary: "entity_to_document_similarity"`.
  - Never echoes raw entity property values in the response.

## Verification
- **Unit tests:** `cargo test -p aikoql --bin aikoql -- entity_related_docs every_post_route_that_hands_its_body_to_a_tool_is_checked` — **2/2 passed** (`0.19s`).
- **Blind red-team audit:** `docs/FABRIC-TASK015-P2-HYBRID-KG-RED-TEAM.md` — 11 findings, 10 fixed.
- **Live 4-DB NYC 360 showcase:** `aikoql_p2_entity_related_docs` added to `india-gov-data-fabric/scripts/showcase-multi-db-nyc360.ps1`.
