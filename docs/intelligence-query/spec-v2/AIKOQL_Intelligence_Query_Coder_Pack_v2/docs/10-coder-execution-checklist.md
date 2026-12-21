# 10 — Coder execution checklist and required completion report

## Before coding

- [ ] Pin exact base branch and commit SHA.
- [ ] Read docs 01–09 in this pack.
- [ ] Inspect current compiler parser and enumerate every AST statement variant.
- [ ] Demonstrate complete input consumption with tests for trailing tokens and second statements.
- [ ] Trace authenticated subject/roles/tenant/purpose into semantic compile and actual execution.
- [ ] Prove explain/preflight is non-executing.
- [ ] Identify actual provenance/evidence fields in query result records.
- [ ] Inspect cancellation, deadlines, policy version and ontology snapshot facilities.
- [ ] Run baseline Training tests and relevant Rust/MCP/SDK tests before modifications; record outputs.
- [ ] Decide crate/module placement without introducing dependency cycles.

## While coding

- [ ] Preserve the Training package's existing responsibilities and public behavior.
- [ ] Keep `generators/query.py` deterministic and scenario-driven.
- [ ] Keep `chat.py` clearly marked as POC until it delegates to production-safe server path.
- [ ] Add a dedicated read-only Intelligence gateway; do not trust generic `tool_aikoql` to be read-only.
- [ ] Use the real parser/compiler and semantic query path.
- [ ] Enforce immutable server identity and tenant scope.
- [ ] Build evidence on the host; validate every answer claim and citation.
- [ ] Add AC IDs to test names or test metadata.
- [ ] Add negative tests for every security boundary, not just happy-path tests.
- [ ] Preserve deterministic tests and all current assertions.

## Before marking complete

- [ ] Every applicable AC in doc 07 has a test and recorded pass evidence.
- [ ] All existing Training tests pass unchanged.
- [ ] Relevant Rust workspace, compiler, MCP and SDK tests pass.
- [ ] Preview mode has a proven zero-execution count.
- [ ] All AST mutation/admin forms are rejected before dispatch.
- [ ] Cross-tenant and hidden-field tests show zero leakage.
- [ ] Invalid citations and forged evidence IDs are rejected.
- [ ] Audit coverage is 100% for attempted execution and denied/preview requests.
- [ ] Benchmark results include denominators, per-capability breakdown and held-out split metadata.
- [ ] No Sev-1/Sev-2 issue remains for beta.
- [ ] Docs, API examples, schemas, runbook, rollback and known limitations are updated.

## Required coder completion report

The implementation is not complete without a report containing:

1. Base commit SHA and resulting commit/PR links.
2. Final crate/module layout and why it avoids duplicate engine responsibilities.
3. Existing modules reused, extended, or intentionally not reused.
4. AC traceability matrix: AC ID → source path/function → test name → result.
5. Exact commands run and pass/fail output summaries; explicitly list tests not run.
6. Security evidence: identity spoofing, tenant isolation, mutation rejection, prompt injection, evidence forgery, citation validation and audit coverage.
7. Benchmark report: dataset version, split, case counts, provider/model/prompt versions, metrics, denominators and latency/cost profile.
8. Known gaps, risks and deferred work.
9. Deployment flags/defaults and rollback procedure.
10. Explicit statement whether the feature is preview-only, internal execute, beta-ready or GA-ready, with gate evidence.

A statement such as “implemented”, “tests pass” or “production ready” without this evidence is not an acceptable completion report.
