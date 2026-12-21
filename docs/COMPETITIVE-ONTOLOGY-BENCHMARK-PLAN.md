# Competitive Ontology Audit & Benchmark Plan

**Date:** 2026-12-21  
**AIKOQL baseline:** `main` (`d415c8ac`, post-PR #90), with open PR #80 (`SCALE-01..10`) and PR #91 (`Studio Next`) noted separately.  
**Unity Catalog OSS baseline:** [`unitycatalog/unitycatalog` branch `ontology`](https://github.com/unitycatalog/unitycatalog/tree/b71d00c6a4ce56a24d05c8c3d056de25d1f749cf) (`b71d00c6`, 2026-12-16) — **source-code audited**.  
**Snowflake baseline:** Public docs/announcements for Horizon Catalog **Business Ontology** (private preview announced 2026-11-03) and **Semantic Views** / **Cortex Analyst** — **not source-audited or runtime-tested**.

This document replaces preliminary assumptions with verified source-code facts and defines a reproducible 5-cell benchmark suite anchored on the existing harness in `benchmarks/ontology/` and `benchmarks/scripts/`.

---

## 1. Source-Code Audit: Corrections to Preliminary Assumptions

Auditing the actual `ontology` branch of Unity Catalog OSS (`b71d00c6`) and AIKOQL `main` (`d415c8ac`) corrected several claims from the preliminary discussion:

| Claim in Preliminary Discussion | Verified Reality | Source |
|---|---|---|
| Unity Ontology cardinality *"Not established"* | **Implemented in OSS:** `RelationshipCardinality` enum supports `MANY_TO_ONE`, `ONE_TO_ONE`, `ONE_TO_MANY`, `MANY_TO_MANY`. | `api/all.yaml:4974-4977` |
| Unity Ontology inheritance *"Not established"* | **Implemented in OSS:** `CHILD_OF` (`rdfs:subClassOf`), `EQUIVALENT_TO` (`owl:equivalentClass`), `REPLACES`, `CHILD_RELATIONSHIP_OF` (`rdfs:subPropertyOf`), `EQUIVALENT_RELATIONSHIP` (`owl:equivalentProperty`). | `api/all.yaml:5185-5205` |
| Unity Ontology supports RDF, OWL, OKF, **Ossie** today | **Correction:** RDF/OWL (Turtle import/export) work today; **Ossie and OKF are explicitly marked "planned"** in UC OSS docs. | `docs/usage/ontology.md` |
| Unity Ontology OSS search ranking | **Keyword-only:** `KeywordRanker.java` ranks `TITLE`/`DESCRIPTION`/`BODY` tiers with strict AND-term matching (1–3 keywords). No vector/reranker/entity-link retrieval in the OSS branch. | `KeywordRanker.java` |
| Unity `ontology_submit_feedback` feeds learning loop | **Log-only in OSS:** records feedback to server logs and *"stores nothing"*. | `docs/usage/ontology.md` |
| AIKOQL interchange *"coverage requires audit"* | **Expanded on `main`:** ODCS v3.1.0 / v3.0.0 export + v2.2.x compat import, DataHub & OpenMetadata (`catalog.rs`), OSSIE 0.3, dbt 1.12, JSON-LD, RDF Turtle — with explicit loss reports (HTTP 422 on unapproved drop/approx). | `docs/ONTOLOGY-INTERCHANGE.md` |
| AIKOQL *"no independent correctness harness"* | **Harness already exists:** `dataset_b` (financial metrics, FX, rounding, fan traps), `ontology_dataset_a/c/d` (FK/identity/schema extraction), `ontology_compat.py` (restart, downgrade, SIGKILL recovery). Head-to-head runs against UC OSS / Snowflake are still **unrun**. | `benchmarks/ontology/`, `benchmarks/scripts/` |

---

## 2. Side-by-Side Architecture Matrix (Verified Facts Only)

| Dimension | AIKOQL (`main` `d415c8ac`) | Unity Catalog OSS (`b71d00c6`) | Snowflake Business Ontology (docs only) |
|---|---|---|---|
| **Core abstraction** | First-class `KnowledgeObject` (`OntologyDef`) | `Domain` (flat), `Page` (gold), `Snippet` (bronze) | Canonical business concepts + Semantic Views |
| **Inheritance & axioms** | Single inheritance (`parent`), cycle check, forest validation | `CHILD_OF` / `EQUIVALENT_TO` / `CHILD_RELATIONSHIP_OF` links; `axioms` stored as **unparsed Turtle text** (max 64 KiB) | Typed concept relationships (exact axiom rules not public) |
| **Relationship cardinality** | Explicit enum + `max_count` + `dangling_policy` | Explicit enum (`1:1`, `1:N`, `N:1`, `N:M`) | Not verified publicly |
| **Financial / metric semantics** | Additive, semi-additive (`last_in_period`, `carry_forward`), decimal precision, currency & dated FX | SQL/YAML `METRIC_VIEW` asset reference; no native metric expression engine in ontology model | Executable `Semantic Views` (SQL layer) |
| **Search & retrieval** | Hybrid (BM25 + vector ANN + RRF + reranker + entity links) | Keyword-only AND-term tier ranker (`KeywordRanker`) | Cortex Analyst NL-to-SQL over Semantic Views |
| **Access / leakage model** | Kernel property masking (strips derived `ko.semantic` summary & embedding); anti-oracle cross-tenant `NOT_FOUND`; `filter_secrets` (11 kinds) | **Pages are NOT filtered by table permissions** (only links inside pages are hidden); snippets admin-only directly, table-ACL-filtered on MCP search | Horizon Catalog RBAC + policy enforcement (private preview) |
| **MCP surface** | Full MCP server (incl. `ontology_context`, `ontology_search`, `ontology_export/import`, `metric_query`, `metric_answerable`) | 5 tools at `/api/2.1/unity-catalog/mcp/ontology`: `ontology_search`, `ontology_get_asset_info`, `ontology_create_page` (draft), `ontology_submit_feedback` (log only), `ontology_list_domains` | MCP via Cortex AI Gateway (exact ontology tool list unverified) |
| **Interchange standards** | OSSIE 0.3, dbt 1.12, ODCS v3.1/v3.0 (+ v2.2 import), DataHub, OpenMetadata, JSON-LD, RDF Turtle | RDF/OWL Turtle (working); OSSIE & OKF (planned) | Horizon Context metadata connectors (public preview) |
| **Deployment** | Single self-hosted binary (air-gapped / sovereign capable) | JVM server + Python/Rust/Bun toolchain (Apache 2.0) | Managed cloud only |

---

## 3. Strategic Gaps Still Open (Where AIKOQL Must Execute)

1. **Continuous enterprise learning loop (P0):** UC OSS has explicit bronze→gold snippet sync (with 75% / >10 fail-safe deletion guard) and commercial Unity Ontology learns from query logs/BI/agent traces. AIKOQL has discovery/proposals/evidence/experience capture, not yet continuous log/BI mining into reviewable proposals.
2. **Upstream source permission sync (P0):** Internal masking/tenant isolation is strong, but live revocation when Postgres/Unity/Snowflake grants change is unverified.
3. **Ontology health scoring (P1):** No unified domain-level health score (freshness, conflict density, mapping coverage, evidence strength, unused definitions).
4. **UC OSS interoperability fixture (P1):** Add a real import/export adapter test against UC OSS's Turtle fixture (`examples/knowledge-demo/ontology/acme-enterprise.ttl` and `ai/knowledge/tests/fixtures/typed-page-fixture.ttl`).
5. **Head-to-head execution (P1):** None of the 5 cells below have been executed against a running UC OSS or Snowflake instance yet.

---

## 4. Reproducible 5-Cell Competitive Benchmark Plan

Every cell uses **frozen inputs**, **zero-tolerance numerical oracles** (where applicable), and **published failure counts** — no marketing scores.

### Cell 1 — Financial & Temporal Metric Correctness (`dataset_b`)
- **Existing fixture:** `benchmarks/ontology/dataset_b/` (`data.json`, `ontology.json`, `questions.json`, `expected.py`, `expected.json` — digest-pinned).
- **What it tests:**
  - Timezone midnight rollover (O2 `23:30 NY Jan 31` vs UTC Feb 1; O6 `00:10 IST Feb 1` vs NY Jan 31).
  - FX rate-type isolation (closing vs average rate rows).
  - Exact decimal half-away-from-zero rounding (INR edge cases).
  - Semi-additive balances (`last_in_period` = `1750` vs `carry_forward` = `11750`, same-day tie error).
  - Fan-trap refusal (`order` revenue by `sku` must fail with `relationship_missing`).
  - Answerability refusals (absent concept, unmapped class, draft metric, ambiguous alias, missing time grain).
- **Competitor comparison:** Load equivalent tables into DuckDB/UC OSS (`METRIC_VIEW` / Turtle ontology) and Snowflake (`Semantic Views`), then evaluate the same `questions.json` via each platform's agent/MCP endpoint.
- **Pass rule:** Exact numerical match (`tolerance = 0`) + correct refusal classification.

### Cell 2 — Cross-Source Discovery & Identity Reconciliation (`dataset_a`, `dataset_c`, `dataset_d`)
- **Existing fixtures:** `ontology_dataset_a.py` (Postgres + SQLite + MongoDB with held-out renamed foreign keys, composite keys, M:N bridge, duplicate accounts), `ontology_dataset_c.py` (held-out ClickHouse + Postgres device-intel case), `ontology_dataset_d.py` (schema extraction P/R/F1).
- **What it measures:** FK discovery P/R/F1 (dev vs held-out splits), identity key recovery with stripped PKs/FKs, authority-ranked conflict preservation (equal-rank conflicts remain unresolved).
- **Competitor comparison:** Compare against UC OSS `ai/knowledge/src/unitycatalog/knowledge/generators/derive_ontology.py` on the same stripped schemas.

### Cell 3 — Interchange Round-Trip Fidelity
- **Fixtures:** AIKOQL `dataset_b/ontology.json` + UC OSS `examples/knowledge-demo/ontology/acme-enterprise.ttl` + `typed-page-fixture.ttl`.
- **Matrix:**
  - AIKOQL → `odcs_3_1` / `odcs_3_0` / `datahub` / `openmetadata` / `ossie_0_3` / `dbt_1_12` / `jsonld` / `rdf_turtle` → AIKOQL.
  - UC OSS Turtle export → AIKOQL `ontology_import` (and reverse) measuring exact constructs mapped vs approximated vs dropped vs unsupported.
- **Metric:** Per-construct preservation rate (`classes`, `parents`, `properties`, `cardinality`, `metrics`, `dimensions`, `rules`, `constraints`, `mappings`, `sensitivity`) — zero silent drops allowed.

### Cell 4 — Governance, Tenant Isolation & Anti-Leakage
- **Tests:**
  - Hidden property/table ACL: verify neither raw values, summaries, embeddings, nor ontology links leak to unauthorized callers. *(Specifically note UC OSS's design: pages stay visible when table ACL is revoked; only links are hidden.)*
  - Cross-tenant KOID lookup: verify anti-existence-oracle (`NOT_FOUND` vs `ACCESS_DENIED`).
  - Secret/PII redaction recall & false-positive rate across `ALL_KINDS` (`secret_filter.rs`) + documented R8.1 bypasses.
  - `ontology_compat.py` crash/restart/downgrade/SIGKILL checks.

### Cell 5 — Agent Context Efficiency & Answer Accuracy
- **Protocol:** Mirror UC OSS's `examples/knowledge-demo/eval/run_eval.py` (3 arms: `baseline`, `knowledge`, `knowledge-nohint`; fixed reader model; majority over repeated runs) **and** AIKOQL's `benchmarks/results/agent-ab/` harness.
- **Measure:** Answer correctness (EM / F1 / exact numeric), median turns, median wall latency, total tokens (incl. tool-schema overhead: compare `--tool-profile core`/`code` vs full profile), and cold/warm $/run.
- **Rule:** Never compare absolute scores across different reader models; report **paired deltas** on the exact same frozen corpus and question set.

---

## 5. Execution Sequence

1. **Run Cell 1 (`dataset_b`) & Cell 3 (UC OSS `.ttl` fixture import/export)** against AIKOQL `main` and record baseline JSON under `benchmarks/results/ontology/`.
2. **Run UC OSS `ontology` branch (`b71d00c6`)** locally using `examples/knowledge-demo/run_demo.sh up --auth` and execute Cells 1, 3, 4, and 5 against the exact same fixtures.
3. **Publish report** comparing measured numbers side-by-side (including every failure and refusal), alongside Snowflake results once a preview account is available.
4. **Prioritize follow-up PRs** strictly from measured gaps: (a) UC OSS Turtle import/export fidelity, (b) continuous query/trace-to-proposal pipeline, (c) domain health score panel in Studio Next.
