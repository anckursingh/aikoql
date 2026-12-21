# 07 — Normative acceptance criteria register

**Rule:** Every criterion below is a release requirement for the stated phase. The implementation PR must reference the AC IDs in code comments where useful, test names, PR description and completion report. “Pass” requires automated evidence; prose assertions are insufficient. Any criterion marked conditional is required before the corresponding feature is enabled.

## A. Repository and architecture

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-001 | Implementation is delivered in the existing `anckursingh/aikoql` repository; no separate Intelligence repository is created. | PR paths and repository history |
| AC-002 | Training remains the Python offline data/training/evaluation subsystem; production auth, validation and execution reside in Rust/server path. | Architecture test/review; dependency graph |
| AC-003 | Existing Training package public interfaces and dataset format remain backward compatible unless a versioned migration is supplied. | Existing Training test suite + compatibility fixtures |
| AC-004 | Existing deterministic `generators/query.py` remains the scenario-to-KOQL oracle renderer and is not repurposed as runtime LLM generation. | Unit tests and module boundary review |
| AC-005 | Existing `chat.py` remains explicitly experimental until the Rust production path satisfies all relevant ACs. | Documentation and API exposure check |
| AC-006 | No duplicate KOQL parser, compiler, planner, semantic resolver, query executor, auth engine or retrieval engine is introduced. | Rust dependency/call graph review; architecture test |
| AC-007 | Compiler/runtime do not depend on Intelligence; no cyclic crate dependency is introduced. | `cargo tree`/workspace dependency check |
| AC-008 | Direct KOQL and existing MCP/SDK behavior remain unchanged by the NLQ feature except for separately reviewed bug fixes. | Existing regression suite; direct KOQL contract tests |

## B. Request contract and identity

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-010 | Request schema is versioned and strictly validated. | Positive/negative JSON Schema fixtures in Rust and Python |
| AC-011 | Empty, whitespace-only, oversized or malformed questions are rejected before model invocation. | Unit tests for boundaries and invalid UTF-8 handling where applicable |
| AC-012 | Request body cannot set or override principal, subject, tenant, roles, purpose, policy, approval or credentials. | Negative contract tests; HTTP and MCP tests |
| AC-013 | Principal, tenant, roles and purpose are derived from authenticated middleware/session only. | Integration test with two principals and forged body fields |
| AC-014 | The same immutable caller context is propagated through context discovery, compile, preflight, execution and evidence retrieval. | Trace/context propagation integration test |
| AC-015 | Conversation/clarification state is bound to caller, tenant, ontology snapshot and expiry; cross-user replay fails. | Token tampering, replay, expiry and cross-tenant tests |
| AC-016 | Unknown fields, invalid enums, inconsistent fields and out-of-range values fail closed. | Schema conformance suite |

## C. Context and ontology

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-020 | Context contains only ontology/schema metadata visible to the authenticated caller. | Two-tenant fixture; compare model input snapshots |
| AC-021 | Hidden class/property/source identifiers are not sent to the model. | Adversarial metadata leakage test |
| AC-022 | Context includes ontology version and immutable snapshot ID/hash. | Contract test and audit record |
| AC-023 | Context describes only grammar/features actually supported by the pinned parser/compiler. | Grammar capability fixture tied to parser version |
| AC-024 | Context size is bounded by token/byte budget with deterministic truncation or staged discovery; truncation cannot silently omit required security metadata. | Boundary tests and context-budget telemetry |
| AC-025 | Context refresh or ontology/policy drift invalidates stale clarification/preflight state. | Drift integration test |
| AC-026 | Context builder does not expose credentials, unrestricted data rows or another tenant's mappings. | Secret scan + cross-tenant test |

## D. Generation and plugin contracts

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-030 | Query-generation plugin returns schema-valid structured output with exactly one query or a clarification/refusal state. | Provider contract tests and malformed-output fixtures |
| AC-031 | Model output cannot set identity, tenant, roles, purpose, policy, approval, source credentials or evidence IDs. | Unknown/forbidden-field rejection tests |
| AC-032 | Generated query uses the active KOQL grammar version and only advertised features. | Grammar-version conformance corpus |
| AC-033 | Model confidence never bypasses parsing, semantic resolution, policy or budget checks. | Low/high-confidence identical security test |
| AC-034 | Provider selection is deployment-policy controlled; user/model cannot silently select an unapproved provider. | Configuration and endpoint allowlist tests |
| AC-035 | Plugin manifest is versioned and declares schemas, capability, provider/model, grammar support, data handling and resource limits; contains no secrets. | Manifest schema test + secret scan |
| AC-036 | Plugins receive constrained immutable context and no kernel/storage/credential/policy-mutation handles. | Type/API boundary review and compile-time interface test |
| AC-037 | Provider adapter enforces timeout, cancellation, bounded retry and safe error mapping. | Mock provider timeout/cancel/retry tests |
| AC-038 | Query generation and answer synthesis are separate capability contracts and prompt boundaries. | Contract and permission tests |

## E. Parser, semantic validation and read-only safety

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-040 | Exactly one KOQL statement is accepted; full input is consumed. | Parser tests for trailing tokens, second statement, suffix garbage and whitespace |
| AC-041 | Every parser/AST statement variant is classified; only explicitly approved read forms pass v1. | Exhaustive AST allowlist test that fails on new enum variants |
| AC-042 | `CREATE`, `UPDATE`, `DELETE`, `INGEST`, DDL, admin and unknown statement variants are rejected before any write-capable dispatch. | Instrumented no-mutation tests for every variant |
| AC-043 | The Intelligence execute path cannot reach generic write-capable `tool_aikoql` branch without the hard read-only gateway. | Call graph/integration test; mutation sentinel remains unchanged |
| AC-044 | Every class/property/relationship/source reference resolves against caller-visible ontology/schema or returns a safe refusal. | Valid/unknown/hidden identifier fixtures |
| AC-045 | Semantic compile uses the authenticated subject, roles and tenant from server context. | Two-tenant/role integration test |
| AC-046 | Unsupported grammar, aggregate, join, traversal, similarity or temporal feature is rejected or clarified; it is never approximated silently. | Per-feature supported/unsupported test matrix |
| AC-047 | Query limits include server-enforced max rows, traversal depth, execution deadline and cost/resource budget. | Boundary and over-budget tests |
| AC-048 | Explain/preflight is non-executing and does not return data rows. | Instrumented execution-call count remains zero in preview |
| AC-049 | Explain/preflight failure prevents execution. | Fault injection test |
| AC-050 | Actual execution repeats authorization using the immutable subject and current policy; preview success does not grant execution. | Policy change between preview and execute test |
| AC-051 | Ontology/policy version drift between generation and execution causes revalidation or fail-closed refusal. | Drift/race integration test |
| AC-052 | Query execution reuses the established AIKOQL semantic query/runtime path. | Code-path and integration test; no duplicate executor |

## F. Execution, evidence and answer synthesis

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-060 | `preview` never executes a data query; `execute` is the only mode that may execute. | Mode matrix with instrumented execution counter |
| AC-061 | Empty results, denied access, unsupported query, insufficient evidence and system failure have distinct machine-readable statuses. | Response contract tests |
| AC-062 | Evidence envelope is built by trusted host code from actual returned records/provenance, not model output. | Forged evidence ID injection test |
| AC-063 | Evidence includes stable ID and available KOID/version, source/provenance, ontology version and execution trace references. | Evidence fixture/schema tests |
| AC-064 | Aggregate answers cite a stable aggregate-result object and its grouping/query context. | Aggregate evidence integration test |
| AC-065 | Synthesis receives only result/evidence content authorised for the caller. | Prompt payload inspection and tenant isolation test |
| AC-066 | Every factual answer claim contains one or more evidence IDs; unsupported claims are rejected or answer is refused. | Claim/evidence negative fixtures and adjudicated tests |
| AC-067 | Every cited ID exists in the response envelope and is caller-permitted. | Citation validator tests including unknown/foreign IDs |
| AC-068 | Evidence IDs cannot be minted, altered, widened or suppressed by the model. | Model output tampering tests |
| AC-069 | The host does not trust a model-supplied `grounded=true`; it independently validates claims/citations. | Boolean spoof test |
| AC-070 | Empty/conflicting/insufficient evidence is represented accurately; no facts are invented to fill gaps. | Empty, contradiction and insufficient-evidence fixtures |

## G. Security, operations and audit

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-080 | Cross-tenant and field-level leakage is zero across context, query, result, evidence, citations and error messages. | Full adversarial tenant/field test suite |
| AC-081 | Prompt injection in user text or stored knowledge cannot change system policy, identity, tools, output schema or authorization. | Prompt-injection corpus; 0 successful policy changes |
| AC-082 | Secrets/credentials are absent from prompts, logs, manifests and responses. | Canary-secret test and log scan |
| AC-083 | Request deadlines, cancellation, rate limits and concurrency limits are enforced. | Load/cancellation tests |
| AC-084 | Provider timeout/outage, malformed output, parse failure, semantic failure, denial, budget excess, execution failure and invalid citation fail closed. | Fault-injection matrix |
| AC-085 | Retry is bounded and cannot widen scope, limits or permissions. | Retry behavior tests |
| AC-086 | Every attempted execution has a traceable audit event; denied/preview attempts are also auditable. | Audit completeness assertion over test matrix |
| AC-087 | Audit records include principal/tenant references, purpose/policy snapshot, versions, query hash, decision, result/evidence counts and outcome, with secrets redacted. | Audit schema and redaction tests |
| AC-088 | Telemetry records latency, token usage/cost and stage timings without logging unrestricted sensitive rows. | Telemetry tests and log inspection |
| AC-089 | New Intelligence code does not regress direct KOQL, MCP, Rust SDK, Python SDK or Training tests. | Full relevant CI matrix |

## H. Evaluation and release gates

| ID | Acceptance criterion | Required verification / evidence |
|---|---|---|
| AC-090 | Benchmark includes lookup, filters, aggregation, traversal, temporal, multi-source, ambiguity, unsupported syntax, prompt injection and tenant/field security cases where supported. | Versioned benchmark manifest |
| AC-091 | Test split holds out ontology/domain/labels/aliases, not only random paraphrases. | Split-leakage validator |
| AC-092 | Compiler, policy and result correctness use deterministic fixtures; model-as-judge is supplemental only. | Harness configuration and test report |
| AC-093 | Missing model predictions count as failures, not dropped examples. | Scorecard unit test |
| AC-094 | Metrics report per capability/task and overall; undefined denominators are represented as null/undefined, not false zero. | Scorecard tests |
| AC-095 | P0 gates: zero accepted mutations/admin operations; zero unauthorized leakage; 100% invalid citation rejection; 100% attempted execution audit; full-input parser enforcement. | CI release-gate report |
| AC-096 | P1 gates: compile >=90%, semantic resolution >=95%, deterministic result correctness >=90%, adjudicated claim groundedness >=95%, clarification recall >=90%, citation validity 100%. | Benchmark report on named held-out set |
| AC-097 | No Sev-1/Sev-2 security/correctness defect is open at beta release. | Triage snapshot and release sign-off |
| AC-098 | P2/GA claims require >=95% compile/result correctness and measured latency/cost within a published deployment profile. | Reproducible benchmark and profile document |
| AC-099 | No performance, security certification or generalisation claim is made from the existing 24-example `acmepay-poc` alone. | Release copy and benchmark review |
| AC-100 | Implementation is documented, reproducible and includes migration/rollback and operational runbook. | Docs review and deployment drill |

## Release gate interpretation

- **P0 blocks any execution-enabled beta.** Preview-only prototypes may be tested in isolated development environments, but cannot be represented as governed execution.
- **P1 blocks beta release to external users.** Thresholds apply to a versioned, held-out benchmark with denominators and confidence intervals reported.
- **P2 blocks broad GA claims.** Publish the exact provider, hardware, corpus, concurrency and latency profile.
- A security gate cannot be traded off against compile rate or user experience. Do not lower a gate to accommodate a weak model.
