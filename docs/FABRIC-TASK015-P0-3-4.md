# TASK-015 P0-3 / P0-4 milestone — agent ontology tools + entity_resolve

**Date:** 18 December 2026  
**Branch:** `feat/ontology-studio-integration` (PR #90)  
**Scope:** the bounded P0-3/P0-4 slice chosen for this milestone — the
agent-facing ontology tools (`ontology_context`, `ontology_search`,
`describe_class`, `relationship_path`, `query_plan`, `capability_manifest`) and
the `entity_resolve` tool alias to the existing canonical-entity reconciliation
path. Not claimed: the full P0-4 canonical-entity agent contract beyond the
existing `sources/resolve` surface, and the P1/P2 roadmap.

## RED-first

Before implementation there was no `ontology_context` tool and no `entity_resolve`
MCP name: `crate::tool_registry::is_known_tool("ontology_context")` and
`is_known_tool("entity_resolve")` were false, and `tool_ontology_context` did not
exist (the test module failed to compile). The milestone adds tests that pin the
new behaviour, then the implementation, then this doc.

## What changed

- `crates/services/api/mcp/src/tools/agent_knowledge.rs`
  - `tool_ontology_context` + pure `ontology_context_json`: active ontology summary.
  - `tool_ontology_search` + `ontology_search_json`: canonical-name search.
  - `tool_describe_class` + `describe_class_json`: class properties/identity/edges.
  - `tool_relationship_path` + `relationship_path_json`: direct/one-hop paths.
  - `tool_query_plan`: compile + explain a query without reading a row.
  - `tool_capability_manifest`: agent-readable tool/group catalogue.
  - `ontology_context_tests` extended for search/describe/path.
- `crates/services/api/mcp/src/sources/resolve.rs`
  - `tool_entity_claims`: read-only canonical-entity/claims/contradictions view
    (the P0-4 read path), with a regression test.
- `crates/services/api/mcp/src/tool_registry.rs`
  - registered the tools, their schemas, and their dispatch arms
    (`entity_resolve` → `sources::resolve::tool_sources_resolve`).
- `crates/services/api/mcp/src/api_rest.rs`
  - `GET /api/v1/ontology/context` and `GET /api/v1/capability-manifest`;
    `POST /api/v1/ontology/search|describe|path|plan`.
- `crates/services/api/mcp/src/authz.rs`
  - the read-only ontology tools are added to `READ_TOOLS`; `entity_resolve`
    remains a write (it materialises canonical entities).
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
