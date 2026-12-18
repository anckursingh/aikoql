# TASK-015 P0-3 / P0-4 milestone — agent ontology context + entity_resolve

**Date:** 18 December 2026  
**Branch:** `feat/ontology-studio-integration` (PR #90)  
**Scope:** the bounded P0-3/P0-4 slice chosen for this milestone — an
agent-facing `ontology_context` summary and the `entity_resolve` tool alias to the
existing canonical-entity reconciliation path. Not claimed: `describe_class`,
`relationship_path`, `query_plan`, `ontology_search`, a full capability manifest,
and the P1/P2 roadmap.

## RED-first

Before implementation there was no `ontology_context` tool and no `entity_resolve`
MCP name: `crate::tool_registry::is_known_tool("ontology_context")` and
`is_known_tool("entity_resolve")` were false, and `tool_ontology_context` did not
exist (the test module failed to compile). The milestone adds tests that pin the
new behaviour, then the implementation, then this doc.

## What changed

- `crates/services/api/mcp/src/tools/agent_knowledge.rs`
  - `tool_ontology_context` + pure `ontology_context_json` helper: active ontology
    summary (koid/version/as_of, namespace/label/source, counts, class names,
    relationship edges, source names), read-only, no raw values/secrets.
  - `ontology_context_tests` module: counts/names and crosswalk-without-raw-values.
- `crates/services/api/mcp/src/tool_registry.rs`
  - registered `ontology_context` and `entity_resolve` in the ingestion group,
    their tool schemas, and their dispatch arms (`entity_resolve` →
    `sources::resolve::tool_sources_resolve`).
- `crates/services/api/mcp/src/api_rest.rs`
  - `GET /api/v1/ontology/context` → `tool_ontology_context`.
- `crates/services/api/mcp/src/authz.rs`
  - `ontology_context` added to `READ_TOOLS` (read-scoped tokens may call it);
    `entity_resolve` remains a write (it materialises canonical entities).
- `docs/evidence/p0-3-4-tests.log` — captured test evidence.

## Tests

- `tools::agent_knowledge::ontology_context_tests` — 2 passed.
- `transport::tcp_auth_tests::every_listed_tool_and_tools_more_is_known` — passed
  (new names are listed and known).
- `transport::tcp_auth_tests::every_tool_refuses_an_argument_it_does_not_declare`
  — passed (both new tools reject undeclared arguments).
- `api_rest::tests::every_post_route_that_hands_its_body_to_a_tool_is_checked` —
  passed.
- `api_rest::tests::aikoql003_a_rest_body_is_checked_as_the_tools_arguments_after_auth`
  — passed.

Full test evidence: `docs/evidence/p0-3-4-tests.log`.

## Remaining (not claimed)

- P0-3: `describe_class`, `relationship_path`, `query_plan`, `ontology_search`,
  `capability_manifest`.
- P0-4: full canonical entity contract beyond the existing `sources/resolve`
  surface (agent-visible per-entity claims/contradictions lineage shape,
  crosswalk review tooling).
- P1/P2: federation/freshness, authoring/versioning, per-row provenance,
  connectors/CDC, HA, observability.
