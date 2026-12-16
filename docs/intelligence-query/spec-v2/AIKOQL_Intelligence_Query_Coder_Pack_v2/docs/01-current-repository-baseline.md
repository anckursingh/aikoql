# 01 — Current repository baseline and disposition

## Inspection scope

Static inspection of the current default branch of `anckursingh/aikoql` on 2026-12-12. Files inspected include `Cargo.toml`, `training/README.md`, `training/pyproject.toml`, the Training query generator, inference protocol, chat wrapper, model schema, scorecard/metrics/context adapter, Training tests, implementation/testing plans, and the MCP semantic query and query tool implementation. No local build, test suite or runtime experiment was performed for this pack.

## Existing components — preserve and reuse

| Existing path/component | Current responsibility evidenced in source | Disposition for Intelligence Query |
|---|---|---|
| `training/` | Python deterministic Training Data Engine; README says it seeds synthetic corpora, derives semantic plans, renders query text, certifies grounded answers, splits leakage-checked datasets and scores models | KEEP as training/evaluation subsystem; do not move into Rust runtime |
| `training/src/aikoql_training/models.py` | Fail-closed typed training-example schema; schema version 2; content-derived IDs and canonical JSON; query target is text KOQL | KEEP; extend only for training/eval data needs. Do not reuse as the production API schema |
| `training/src/aikoql_training/generators/query.py` | Deterministic scenario/semantic-plan to KOQL text renderer; documents real grammar constraints and returns no query for unrepresentable inputs | KEEP; it is an oracle/dataset generator, not the live LLM NLQ generator |
| `training/src/aikoql_training/inference.py` | T-20 structured JSON protocols for query and answer generation; strict field/type/cross-field checks; JSON object is extracted from response text | KEEP for Training POC. Production should use versioned shared contracts and stricter provider output handling; do not assume this module rejects all trailing prose around the JSON object |
| `training/src/aikoql_training/chat.py` | T-16/T-20 POC flow: question → generated query → injected `run_query` callback → result statements → generated answer; machine-readable refusal paths | KEEP as prototype/reference; not production because execution safety/auth/evidence are delegated or not fully enforced by this wrapper |
| `training/src/aikoql_training/context/adapter.py` | Adapter to AIKOQL context compilation via existing client/MCP interface | REUSE concepts and supported context tool; production context broker belongs on the server-side trusted path |
| `training/src/aikoql_training/scorecard.py` and `metrics.py` | Existing model scorecard, including compile, KO precision/recall, groundedness, unknown/refusal and secret-leak metrics; capability breakdown exists | EXTEND with NLQ-specific semantic resolution, intent/result correctness, evidence/citation, temporal, safety and operational metrics |
| `training/tests/` | Tests for query building, chat, metrics, schema and other pipeline stages | EXTEND; preserve all existing assertions and add tests mapped to AC IDs |
| `docs/IMPLEMENTATION-PLAN-TRAINING-DATA.md` | Training milestone plan (T-01 onward) and design rationale | KEEP; cross-reference new Intelligence implementation plan; avoid duplicate Training milestones |
| `docs/TESTING-PLAN-TRAINING-DATA.md` | Training test layers, deterministic oracle, fuzz slices and dataset gates | KEEP; extend only where Training data/evaluation needs it |
| `crates/compiler` | Existing KOQL parser/compiler workspace member | REUSE as the only query parser/compiler authority |
| `crates/runtime` | Existing runtime workspace member | REUSE existing execution machinery; do not implement a parallel executor |
| `crates/services/api/mcp/src/semantic_query.rs` | Shared semantic compile/run path; caller subject/roles/tenant passed into semantic compile | REUSE via an internal service/gateway interface; do not bypass its subject scoping |
| `crates/services/api/mcp/src/tools/query.rs` | MCP `tool_aikoql`; parses query, handles CREATE branch, semantic query and explain; has helper `execute_readonly` | REUSE lower-level semantic path only after checking its exact auth/tenant semantics; add a dedicated read-only Intelligence path. Never call generic `tool_aikoql` without guarding its write branch |
| `Cargo.toml` | Existing Rust workspace includes kernel, engines, runtime, compiler, MCP, SDKs, ingestion and providers; no Intelligence crate currently listed | ADD scoped Intelligence crate/module after dependency review; add workspace member only if a standalone crate is justified |

## Important constraints discovered

1. `tool_aikoql` currently parses a statement and contains a `CREATE` branch that calls `remember`. The NLQ path must not use a generic query route without a hard read-only gate before any execution dispatch.
2. `semantic_query::compile` takes a caller subject, roles and tenant and resolves against tenant ontology. The new gateway must preserve that exact authenticated scope through preflight and execution.
3. `semantic_query::check_known` and `semantic_answer` have existing unknown-type/empty-answer semantics. Do not replace these with ad-hoc Python validation.
4. The Training query generator is deterministic and scenario-driven; it is not a production plugin registry or live provider adapter.
5. The Training `chat.py` receives `run_query` as an injected callback. It does not itself prove a production-grade complete parser → semantic authorization → read-only → evidence path.
6. `inference.py` extracts the first JSON object using `raw_decode`; a prose wrapper may be tolerated. Production output handling should require the provider's structured response contract and reject ambiguous/multiple payloads according to the final contract.
7. The existing Training scorecard has useful foundations, but its compile fallback can use a static query-head regex when a live `compiled` flag is absent. Production release gates must use real compiler and execution outcomes, never the static fallback.
8. Current workspace version observed in `Cargo.toml`: `0.5.2`; confirm the actual target branch/commit before implementation.
9. KOQL grammar and parser full-input consumption must be reverified against current compiler source and tests. Do not assume a prior note about trailing-token behavior is still accurate without reproducing it on the pinned commit.

## Keep / extend / add / do not do

| Action | Components |
|---|---|
| KEEP | Training package, deterministic query generator, T-20 inference parser, T-16 chat POC, current compiler/runtime, semantic query path, MCP tools, existing Training milestones |
| EXTEND | Training scorecard, evaluation corpus, test fixtures, context metadata and contract conformance tests |
| ADD | Production Intelligence API/service, context broker, provider adapter interface, plugin registry/lifecycle (only if justified), read-only validation gateway, evidence envelope builder, citation validator, audit/telemetry, Rust integration tests |
| DO NOT | Create another repository; put production auth/query execution in Python; duplicate parser/compiler/planner; expose kernel/storage handles to plugins; treat Training `chat.py` as production; route generated queries through a write-capable generic tool without a hard allowlist |

## Required pre-coding recon

Pin branch and commit SHA; inspect `parse` and AST statement variants; prove full-input consumption; inspect semantic query authorization and tenant propagation; prove explain is non-executing; identify result-row provenance fields; identify cancellation/deadline support; inspect MCP auth/session injection; identify ontology snapshot/version pinning; run existing Training and Rust test suites. Record exact file/function names and test commands in the implementation PR.
