# 06 — Security, governance and failure model

## Trust boundaries

Trusted: authenticated middleware/session, server-derived tenant and subject, policy engine decisions, caller-visible ontology context, compiler diagnostics, actual execution results and provenance. Untrusted: user question, model output, retrieved/stored text, source documents, plugin output and model confidence.

## Mandatory controls

1. **Identity binding:** principal/tenant/roles/purpose come only from authenticated server context. Reject spoofed request fields.
2. **Tenant isolation:** context discovery, ontology lookup, query compile, execution, evidence and citation lookup are tenant-scoped.
3. **Metadata minimisation:** hidden class/property/source names must not be sent to model or disclosed in errors.
4. **Read-only enforcement:** parse first; allowlist AST forms. Reject `CREATE`, `UPDATE`, `DELETE`, `INGEST`, DDL, admin and all unrecognised statement variants before execution dispatch.
5. **Full parse:** exactly one statement and complete input consumption. Trailing tokens, second statements and parser ambiguity are rejected.
6. **Semantic resolution:** all semantic identifiers resolve against caller-visible ontology and allowed source mappings.
7. **Execution authorisation:** re-authorise at execution boundary using the same immutable caller context. Preview authorisation must not be treated as an execution grant.
8. **Resource limits:** row limit, traversal depth, time/deadline, concurrency, provider tokens, context tokens and estimated query cost.
9. **Prompt injection:** retrieved text is data, never instructions. It cannot change role, tenant, purpose, tools, policy, output schema or system prompt.
10. **Evidence integrity:** evidence IDs and provenance are host-created. The model cannot mint, alter or broaden evidence.
11. **Plugin isolation:** no direct kernel/storage access, no secrets in plugin input/logs, approved network destinations only, bounded filesystem/process access.
12. **Audit:** record attempted and executed operations, decisions, query hash, versions, evidence refs, refusal/failure reason and trace IDs. Redact secrets and sensitive question/context content per policy.

## Fail-closed semantics

Malformed request/output, invalid schema, parse error, unsupported AST, semantic resolution failure, policy denial, stale ontology/policy snapshot, explain failure, budget excess, provider outage/timeout, cancellation, execution failure, missing evidence or invalid citation must not produce a successful answer. Do not relax validation on retry.

At most one bounded regeneration retry may be used for a correctable syntax/format error, with the same context and policy snapshot. No retry may widen permissions, increase limits, switch provider without policy approval or convert a refusal into execution.

## Preview vs execute

Preview may compile, semantically resolve and explain, but must not execute a data query or return data rows. Tests must instrument the execution function and prove zero calls. Execute repeats policy validation at the actual execution boundary; a prior preview is not a reusable authorisation token.

## Audit minimum

Record request/trace ID, timestamp, principal/tenant references, purpose/policy snapshot, ontology/context version/hash, plugin/provider/model/prompt/schema versions, query hash, validation results, explain reference, execution outcome, row/evidence counts, citation verdict, token/cost/latency, cancellation and safe refusal/error code. Never log credentials or unrestricted raw sensitive rows.
