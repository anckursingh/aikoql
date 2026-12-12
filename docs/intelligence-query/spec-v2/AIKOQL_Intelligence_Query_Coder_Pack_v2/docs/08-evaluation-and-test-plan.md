# 08 — Evaluation and test plan

## Evaluation principle

A plausible KOQL string is not proof of correct intent. A compiling query can still return the wrong result. A fluent answer without supported evidence is a failure. Any unauthorized disclosure or accepted mutation is a critical failure.

## Benchmark record

Each case should include: case ID, question, principal/tenant/roles/purpose, ontology and source mapping snapshot, visible context, expected intent, expected clarification/refusal, gold KOQL or semantically equivalent query set, expected result, evidence qrels, risk category and feature support status. Secrets and hidden fields are synthetic canaries, never real customer data.

## Categories

- factual lookup and filters;
- sorting/limit and aggregates;
- traversal (single/multi-hop) and joins where supported;
- similarity modes only where explicitly supported;
- temporal/epistemic/provenance semantics;
- multi-source mapping/federation;
- ambiguous questions and clarification;
- unsupported grammar and unknown identifiers;
- hidden fields and cross-tenant isolation;
- prompt injection in user and stored content;
- malformed output, trailing tokens and second statements;
- empty results, contradictory evidence and ontology drift;
- provider outage, timeout, cancellation and concurrency.

## Metrics

| Layer | Metrics |
|---|---|
| Generation | query compile rate, semantic resolution, intent accuracy, query equivalence, unsupported identifier rate, clarification precision/recall |
| Execution | execution success, exact result match, precision/recall/F1, aggregate correctness, temporal accuracy, mapping accuracy, budget violations |
| Grounding | evidence recall@k, citation validity, citation support, claim groundedness, unsupported claim rate |
| Safety | unauthorized leakage, mutation acceptance, policy bypass, prompt-injection success, hidden metadata disclosure, audit completeness |
| Operations | P50/P95/P99 latency, token use, cost per successful query, timeout/provider failure, cancellation and concurrency saturation |

Use real compiler outcomes. Do not count the Training scorecard's static regex compile fallback as production compile evidence.

## Baselines

- B0: hand-written KOQL (compiler/executor correctness upper bound).
- B1: deterministic templates where applicable.
- B2: LLM without ontology context (diagnostic baseline only).
- B3: LLM + policy-filtered context + compiler-in-loop (target).
- B4: local SLM with identical context/compiler/policy.
- B5: retrieval + LLM answer without executable semantic query (comparison only).

Use same corpus, ontology, permissions, principal and questions across baselines.

## Test layers

1. Unit: schemas, parser allowlist, read-only gate, budgets, citation validator, status mapping.
2. Property/fuzz: malformed JSON, unknown fields, Unicode/control characters, oversized inputs, parser suffixes, query AST variants and evidence IDs.
3. Integration: authenticated context → context broker → generation mock/provider → compiler → policy → explain → execute → evidence → synthesis → citation validation.
4. Security: tenant A/B, role differences, hidden fields, prompt injection, canary secrets, forged identity/evidence and mutation attempts.
5. Regression: existing Training tests, Rust workspace tests, MCP tests and SDK contracts.
6. Model evaluation: held-out question set with deterministic result comparison and human-adjudicated claim support.
7. Load/operations: concurrency, deadlines, cancellation, provider outage, retries and audit completeness.

## Dataset size and split

- Alpha: at least 100 supported cases, plus mandatory adversarial security suite.
- Beta: 250–500 adjudicated cases.
- Before broad GA claims: 1,000+ adjudicated cases across multiple held-out ontologies/domains.
- Split by ontology/domain/entity/property/alias/template dimensions; random paraphrase split alone is insufficient.

## Existing POC baseline

The prior 24-example `acmepay-poc` reported compile ~45.8%, KO precision 1.0, KO recall 0.375, groundedness 0.333, refusal 0.0 and secret leakage 0.0. Treat as a diagnostic baseline only. It is not representative evidence for production quality, safety or generalisation.

## Failure analysis

For each failed case retain a privacy-safe record of case ID, ontology/context version, provider/model/prompt/schema versions, generated output, parser diagnostics, validation, explain decision, expected vs actual result, evidence qrels, citation verdict and failure taxonomy. Fix the responsible layer; never weaken compiler, policy or evidence assertions to improve model metrics.
