# AikoQL Vertical Niche Expansion Strategy (Niches #6–#10)

This document defines the product strategy, Knowledge Object (KO) models, moat
against incumbents, and executable verification targets for five new verticals
built on the existing `aikoql` kernel and expanded `Embedded` Rust SDK
(`crates/sdk/rust/src/embedded.rs`).

## Existing portfolio (Niches #1–#5)

| Niche | Product | Core primitive |
|---|---|---|
| #1 | Agentic memory & token-budgeted recall | Hybrid recall, BPE budgeting, SDKs |
| #2 | Enterprise Ask (multi-source Q&A) | Grounded citations across DBs/PDFs/MD/images |
| #3 | 3-plane Fabric + AikoQL + ML/SLM plugins | Control plane + data plane + governed plugins |
| #4 | AikoQL Notes (offline encrypted mobile app) | Embedded AES-256-GCM / ChaCha20-Poly1305 vault |
| #5 | `aikoql-agentos` (sandboxed agent OS) | Governed DAGs, Ed25519 envelopes, OCI isolation |

---

## Niche #6 — Compliance, Audit & Regulatory Evidence Vault

- **ICP:** SOC 2, ISO 27001, HIPAA, GDPR, and financial-services GRC teams.
- **Pain:** Auditors ask *"What did you believe on March 14?"* and *"Prove this
  customer's data was legally erased without destroying the audit trail."*
- **Why incumbents fail:** Vector DBs overwrite chunks without point-in-time
  snapshots, provenance, or cryptographic erasure.
- **AikoQL moat:** `get_as_of(koid, ts_ms)`, `find_similar(as_of_ms)`,
  `trace()`/`explain()` with evidence graphs, `prove()` hash-chained audit,
  field/store AEAD encryption, and `forget("erase")`.
- **KO model:**
  - `compliance:policy` (`title`, `framework`, `control_id`, `owner`)
  - `compliance:evidence` (`summary`, `artifact_ref`, `collected_at_ms`) linked
    via outbound `evidences` edge to `compliance:policy`
- **Verification test:** `niche6_compliance_audit_vault` in
  `crates/sdk/rust/tests/vertical_niches.rs`.

## Niche #7 — Contradiction-Aware Engineering Decision Memory

- **ICP:** Platform and product engineering teams using coding agents (Claude
  Code, Cursor, Codex, etc.).
- **Pain:** Stale RFCs, superseded ADRs, and conflicting runbooks cause humans
  and AI agents to build against outdated decisions.
- **Why incumbents fail:** Keyword/embedding search ranks a 2022 deprecated RFC
  next to a 2026 production ADR with no conflict detection or lineage.
- **AikoQL moat:** `list_contradictions(type_name, property, threshold)`,
  `resolve_contradiction()`, `trace()` full revision metadata (`create` →
  `update`, `parent_version`, `timestamp_ms`), and `get_version()`.
- **KO model:**
  - `eng:adr` (`title`, `decision`, `queue_backend`, `status`, `embedding`)
  - `eng.runbook` (`service`, `command`, `owner`) linked via `implements` edge
- **Verification test:** `niche7_engineering_decision_contradictions` in
  `crates/sdk/rust/tests/vertical_niches.rs`.

## Niche #8 — Legal, Contract & Due-Diligence Redline Graph

- **ICP:** Law firms, M&A teams, and procurement departments managing MSAs,
  amendments, and side letters.
- **Pain:** Clauses quietly amend or supersede earlier clauses across closing
  dates; privileged client data cannot leave encrypted local storage.
- **Why incumbents fail:** Flat RAG chunks lack temporal validity and typed
  supersession edges.
- **AikoQL moat:** `Embedded::open_encrypted` (zero plaintext on disk),
  `get_as_of(closing_ts_ms)`, typed `amends`/`supersedes` edges, and
  `trace()`/`explain()` clause lineage.
- **KO model:**
  - `legal:clause` (`deal`, `clause_id`, `cap_usd`, `text`, `effective_date`)
  - Typed relationships: `amends`, `supersedes`
- **Verification test:** `niche8_legal_contract_redline_graph` in
  `crates/sdk/rust/tests/vertical_niches.rs`.

## Niche #9 — AI Codebase Governance (`aikoql-guard`)

- **ICP:** Engineering orgs shipping code with autonomous AI coding agents.
- **Pain:** Static `AGENTS.md`/`CLAUDE.md` files grow stale, lack semantic
  matching against a PR plan, and cannot detect contradicting security rules.
- **Why incumbents fail:** Plain markdown prompt injection wastes context tokens
  and never catches policy drift between PRs.
- **AikoQL moat:** Local-first MCP server backed by `Embedded`, hybrid
  vector+text `find_similar(include_properties: true)` returning invariants in
  a single call (no N+1 `get()`), and `list_contradictions()` flagging
  conflicting rules before code is written.
- **KO model:**
  - `guard:invariant` (`rule_id`, `scope`, `severity`, `enforcement`, `text`,
    `embedding`)
- **Verification test:** `niche9_ai_codebase_governance_guard` in
  `crates/sdk/rust/tests/vertical_niches.rs`.

## Niche #10 — Clinical & Lab Research Evidence Tracker

- **ICP:** Biotech, pharma, and applied-ML research teams tracking hypotheses,
  assays, and literature claims over time.
- **Pain:** Newer experiments overturn earlier hypotheses, causing teams to
  re-run dead ends because belief timelines are lost.
- **Why incumbents fail:** Reference managers and ELNs are silos with no
  contradiction graph or bitemporal belief reconstruction.
- **AikoQL moat:** `list_contradictions()`, `get_version()`, `trace()`, and
  `find_similar` over `research:claim` KOs with confidence and origin tracking.
- **KO model:**
  - `research:claim` (`topic`, `hypothesis`, `result`, `confidence`, `source`,
    `embedding`)
- **Verification test:** `niche10_clinical_research_evidence_tracker` in
  `crates/sdk/rust/tests/vertical_niches.rs`.

---

## Rollout Order

1. **Executable proof (done):** All 5 vertical flows verified end-to-end
   against encrypted `Embedded` `aikoql-v2` in
   `crates/sdk/rust/tests/vertical_niches.rs`.
2. **Fastest developer adoption:** Package **Niche #9 (`aikoql-guard`)** and
   **Niche #7 (ADR/RFC watcher)** as lightweight MCP tools to dogfood on our
   own repos (`aikoql`, `india-gov-data-fabric`, `aikoql-agentos`,
   `aikoql-usecases`).
3. **Highest enterprise ACV:** Package **Niche #6 (Compliance Evidence Vault)**
   and **Niche #8 (Legal Redline Graph)** with auditor export templates and
   air-gapped encrypted deployment.
4. **Domain expansion:** Partner pilots for **Niche #10 (Research Evidence
   Tracker)** once ontology templates are finalized.
