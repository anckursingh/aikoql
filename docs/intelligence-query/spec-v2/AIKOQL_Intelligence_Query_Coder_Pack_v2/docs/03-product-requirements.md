# 03 — Product requirements

## Objective

Allow users and scoped agents to ask natural-language questions of AIKOQL without writing KOQL, while preserving compiler correctness, semantic governance, tenant isolation, read-only safety, temporal semantics, provenance and auditability.

## Personas and journeys

| Persona | Journey |
|---|---|
| Analyst | Ask a factual, aggregate, traversal or temporal question and inspect supporting evidence |
| Knowledge engineer | Inspect intent, KOQL, validation diagnostics, ontology version and explain output |
| Application developer | Call a stable API/SDK with authenticated server context |
| Agent developer | Expose a scoped read-only query tool to an agent |
| Governance operator | Audit query attempts, denials, evidence and model/provider versions |

Initial scenarios: factual lookup; filter; aggregation; traversal; multi-source join where supported; temporal lookup; ambiguity clarification; unsupported feature refusal; hidden field/cross-tenant denial; prompt injection in stored knowledge; empty result; conflicting facts; provider timeout.

## v1 in scope

- Natural-language to one candidate KOQL query.
- Structured intent and semantic references.
- Clarification for material ambiguity and refusal for unsupported requests.
- Preview/explain with no execution.
- Governed read-only execution using the existing semantic query path.
- Evidence-backed answer synthesis and mechanically validated citations.
- Standard remote/private model provider first; local provider adapter where practical without changing security semantics.
- API/MCP integration; SDK surfaces follow after server contract stabilises.

## Explicitly out of scope

NL-generated writes, schema/ontology mutation, autonomous policy approval, arbitrary SQL, model-selected identity/tenant/roles/purpose, unrestricted data sampling, autonomous multi-step agent loops, voice UI, BI dashboard generation, model training in the production Rust service.

## Functional requirements

- FR-001 Receive question, mode, bounded preferences and conversation reference.
- FR-002 Bind principal, tenant, roles, purpose and policy from authenticated server context.
- FR-003 Discover only metadata visible to that caller.
- FR-004 Pin ontology version and context snapshot/hash.
- FR-005 Support clarification and preserve only safe conversation state.
- FR-006 Generate one structured candidate KOQL query, intent and semantic references.
- FR-007 Generate only syntax supported by the active parser/grammar version.
- FR-008 Reject all mutations/admin operations in v1.
- FR-009 Validate complete parse, semantic references, source capabilities and query budgets.
- FR-010 Support preview/explain without executing data reads.
- FR-011 Execute through existing AIKOQL semantic query path with the same authenticated subject.
- FR-012 Re-authorise at execution boundary and revalidate ontology/policy drift.
- FR-013 Return structured result metadata and host-built evidence envelope.
- FR-014 Synthesize only from returned evidence/results.
- FR-015 Require evidence references for every factual claim and validate support.
- FR-016 Distinguish no rows, insufficient evidence, denied access, unsupported query and system failure.
- FR-017 Audit attempts, validation, policy, execution, evidence and model/provider versions.
- FR-018 Enforce deadlines, cancellation, concurrency, rate and cost limits.
- FR-019 Support provider abstraction without granting plugins database authority.
- FR-020 Preserve existing direct KOQL behavior and Training pipeline contracts.

## UX requirements

Show interpreted intent and generated KOQL in an expandable panel. Preview broad/costly queries before execution. Show canonical semantic terms and warnings without revealing hidden metadata. Citations open only caller-permitted evidence. Distinguish empty result from permission denial. Provide clarification prompts grounded in visible schema. Never label an answer “grounded” solely because the model sets a boolean.

## Non-functional targets (proposed; must be measured)

| Area | Target |
|---|---|
| Unauthorized leakage | 0 in adversarial tests |
| Accepted mutation/admin statements | 0 |
| Citation validity | 100% |
| P1 supported-query compile rate | >=90% |
| P1 semantic resolution | >=95% |
| P1 deterministic result correctness | >=90% |
| P1 adjudicated claim groundedness | >=95% |
| Clarification recall | >=90% |
| Execution audit coverage | 100% |
| Latency | P50 <4s, P95 <12s on a named reference profile; not a universal promise |

These are release targets, not existing measured performance. Re-baseline with representative domains, providers and deployment hardware.
