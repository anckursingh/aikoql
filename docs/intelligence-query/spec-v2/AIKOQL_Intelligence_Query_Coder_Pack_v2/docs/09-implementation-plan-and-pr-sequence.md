# 09 — Implementation plan and PR sequence

## Phase 0 — Pin baseline and architecture decisions

Tasks:
- Pin branch and commit SHA; record Rust/Python toolchain and feature flags.
- Reinspect parser full-input behavior and all AST statement variants.
- Trace authenticated subject/roles/tenant from MCP/session into semantic compile and execution.
- Prove explain/preflight does not execute data queries.
- Identify evidence/provenance fields on actual result rows.
- Inspect cancellation/deadline and ontology version mechanisms.
- Decide crate placement (`crates/intelligence` vs service-local module) based on dependency direction; no circular dependencies.
- Freeze API/JSON Schema v2 and compatibility fixtures.

Exit: recon document updated with exact code paths; ADRs approved; AC-001..008 and AC-040 preconditions understood.

## Phase 1 — Contract and read-only safety foundation

PR 1: schemas/types/errors/status model; strict cross-language conformance tests.\
PR 2: complete-input parser wrapper and exhaustive read-only AST allowlist; instrumented mutation sentinels.\
PR 3: authenticated context propagation and context broker with tenant/role-filtered ontology snapshot.

Exit: AC-010..026, AC-040..045, AC-041/042/043 pass. No model invocation required yet.

## Phase 2 — Preview vertical slice

PR 4: provider adapter abstraction and query generation plugin; mock provider first, one approved production provider second.\
PR 5: generated-query schema validation, semantic resolution, limits, explain/preflight and preview endpoint/MCP tool.

Exit: simple lookup/filter/aggregate supported preview; preview executes zero data queries; invalid/hidden identifiers and all mutations fail closed. AC-030..038 and AC-046..049 pass.

## Phase 3 — Governed read-only execution and evidence

PR 6: execute path using existing semantic query/runtime path and execution-boundary reauthorization.\
PR 7: evidence envelope builder, answer synthesis plugin, citation/claim validator.\
PR 8: audit, telemetry, cancellation, deadlines, rate/concurrency and fault handling.

Exit: P0 security gates pass end-to-end. AC-050..089 pass for implemented surface.

## Phase 4 — Integration and beta

PR 9: MCP `intelligence_query`; ensure agent scope cannot expand.\
PR 10: Rust/Python SDK contract clients; Go/TypeScript/Java parity after stable contract.\
PR 11: benchmark corpus, held-out ontology splits, adversarial suite, regression dashboard and deployment profile.

Exit: P1 gates pass; no Sev-1/Sev-2 defect; operational runbook and limitations published.

## Phase 5 — Local model profile and optimisation

Compare standard LLM and local SLM on identical context, compiler, policy and held-out data. Fine-tune only after error analysis shows grammar/context/prompt changes are insufficient. Quantisation/ONNX only where model/runtime supports it. No arbitrary 8M-parameter ceiling. Keep security and correctness gates unchanged.

Exit: local profile independently meets the same P0/P1 gates or is clearly labelled experimental.

## Ownership

| Area | Owner |
|---|---|
| Parser/compiler/planner/runtime/execution | Core compiler/runtime maintainers |
| Ontology/source mapping/context filtering | Fabric/semantic query maintainers |
| Plugin host, generation/synthesis orchestration, evidence validation | Intelligence implementation |
| Agent/MCP exposure and approvals | AgentOS/MCP maintainers |
| Training corpus, model fine-tuning, offline scorecards | Python Training package |
| Security benchmark/release gates | QA/security owner; independent sign-off required |

## PR discipline

- One PR should have one coherent boundary and cite its AC IDs.
- Tests first for security/parser/policy behavior; do not merge an implementation with placeholder or vacuous tests.
- Keep existing assertions; never weaken tests to get green.
- Each PR includes: files changed, architecture impact, AC IDs, tests run and outputs, security implications, migration/rollback and known limitations.
- Do not enable external execute mode before all P0 gates pass.
