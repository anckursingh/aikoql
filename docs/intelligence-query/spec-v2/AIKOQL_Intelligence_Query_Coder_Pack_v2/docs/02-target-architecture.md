# 02 — Target architecture

## Product ownership

Intelligence Query is a cross-family capability, not a fourth product family.

- **Core:** KO truth, KOQL grammar/parser/compiler/planner/runtime/execution and provenance primitives.
- **Fabric:** ontology, source mappings, federation and governance context.
- **AgentOS:** agent tool exposure, orchestration, approvals and session continuity.
- **Intelligence Query:** intent extraction, model/provider invocation, query validation orchestration and evidence-grounded synthesis.

## Target request path

```text
Client / SDK / MCP / Studio / AgentOS
              |
      Intelligence Query API
              |
 Authenticated Request Context (server)
              |
       Context Broker (Fabric)
  visible ontology + allowed features
              |
     Query Generation Plugin
       (LLM; SLM later)
              |
       GeneratedQuery contract
              |
      Read-only Validation Gateway
 complete parse -> semantic resolve -> policy
 -> cost/limits -> explain/preflight
              |
    Existing semantic query execution path
       (Core/Fabric; same subject)
              |
     Results + provenance/evidence
              |
      Evidence Envelope Builder
              |
     Answer Synthesis Plugin
              |
       Citation/claim validator
              |
       Audit + telemetry + response
```

## Service boundaries

### Rust production service

Owns authentication context binding, context discovery, request orchestration, plugin host boundary, KOQL validation, read-only enforcement, authorization, execution dispatch, evidence construction, citation validation, audit, limits, cancellation and API/MCP integration. It must call existing compiler and semantic query machinery.

### Python Training package

Owns deterministic dataset generation, scenario-to-KOQL oracle generation, model training/fine-tuning experiments, offline evaluation, scorecards and benchmark artifact production. It may call the supported SDK/MCP interfaces. It must not become the authority for identity, authorization or production execution.

### Model/provider plugins

Own only inference. Query generation returns a candidate KOQL statement and typed intent/clarification. Answer synthesis returns claims and evidence IDs. Neither plugin has direct database, kernel, storage, policy mutation or credentials access.

## Context broker

Context is generated server-side from the authenticated caller's permitted ontology/schema view. Include ontology version, context snapshot ID/hash, visible classes/aliases, properties/types, relationship endpoints, permitted source mappings, supported grammar/features and relevant temporal semantics. Apply metadata filtering before serialization. No credentials, hidden identifiers, cross-tenant metadata or unrestricted row samples.

## Validation and execution

1. Parse exactly one statement using the real compiler parser.
2. Prove complete input consumption; reject trailing tokens, second statements and malformed suffixes.
3. Require an explicit allowlist of read-only AST forms. v1 must reject all write, ingest, DDL, admin and schema mutation forms before dispatch.
4. Resolve all identifiers against caller-visible ontology/schema and reject unknown/hidden semantic references without revealing hidden metadata.
5. Apply row, traversal, time, token and cost budgets; validate source/join/aggregate/temporal capability.
6. Run non-executing explain/preflight.
7. Re-authorise at the actual execution boundary using the immutable authenticated subject/tenant/roles/purpose.
8. Execute through the existing semantic query path; do not add a parallel query engine.
9. Build evidence references from actual returned records/provenance; do not ask the model to invent them.

## Modes

- `preview`: generate + validate + explain only; zero data execution.
- `execute`: same validation plus authorised read-only execution.
- `clarify`: return a clarification request, no query execution.
- `agent_tool`: same semantics and limits, with the authenticated agent's existing scope.
- `mutate`: unsupported in v1; reject.

## Proposed Rust module layout

Adapt to existing workspace conventions after dependency review. This is a target, not a claim about current files.

```text
crates/intelligence/                 # or crates/services/intelligence if service layering fits better
  api/
  context/
  generation/
  validation/
  execution/
  evidence/
  synthesis/
  plugins/
  providers/
  audit/
  telemetry/
  tests/
```

Keep compiler/runtime ownership in their existing crates. Avoid a dependency cycle: compiler/runtime must not depend on Intelligence.

## Evidence model

Evidence IDs are host-generated and stable within a response. Each item must bind to actual result/KOID/version and, where available, source reference, provenance reference, valid-time interval, epistemic status, ontology version and execution trace. Aggregate claims must cite a stable aggregate-result object with query hash and grouping keys. The synthesis plugin cannot mint or modify evidence.
