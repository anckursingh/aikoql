> Mirrored from the fabric repository for AIKOQL coder visibility. Canonical copy: `anckursingh/india-gov-data-fabric` `docs/aikoql-ontology-expectations.md` (TASK-015). Evidence: `docs/evidence/multi-db-nyc360-20261217.md`.
>
> **Implementation status (PR #90 fix commit):**
> - **AIKOQL-016 / P0-1 keyless row collapse — fixed**: PostgreSQL now uses a content identity with per-occurrence suffixes for keyless rows (matching SQLite/ClickHouse, which also gain duplicate-row occurrence suffixes); the importer refuses duplicate row identities for unkeyed containers instead of silently dropping rows. Red-team report: `docs/FABRIC-TASK015-RED-TEAM.md`.
> - **AIKOQL-017 / P0-2 joined projection — fixed**: `Project` now supports `RowSet::Joined`, filtering both sides while preserving the joined result shape; `RETURN *` and all existing join tests remain green.
> - **Remaining roadmap (not claimed fixed):** full P0-2 multi-hop/traverse projection and governed path surfaces, P0-3 agent ontology context tools, P0-4 full canonical entity/contradiction agent contract, and all P1/P2 items (federation/freshness, authoring/versioning, connectors/CDC, HA, observability).
> - **P0-3/P0-4 milestone (18 Dec 2026):** `ontology_context`, `ontology_search`, `describe_class`, `relationship_path`, `query_plan`, `capability_manifest`, `entity_resolve` and the read-only `entity_claims` canonical-entity view are added as MCP tools (plus REST endpoints) on PR #90; see `docs/FABRIC-TASK015-P0-3-4.md` and `docs/evidence/p0-3-4-tests.log`.
> - **P1-4 milestone + blind red-team pass (19 Dec 2026):** `allow_duplicates` (P1-4a), explicit `deduplicated`/`rejected` counts, event-container pruning, live tenant-scoped `unresolved` KOIDs, and `relinked=0` idempotency (P1-4b), followed by a blind red-team audit (`docs/FABRIC-TASK015-P1-4-RED-TEAM.md`) that uncovered and fixed 12 real bugs (5 P0, 5 P1, 2 P2). Evidence: `docs/evidence/p14-redteam-tests.log` (87/87 targeted Rust tests pass) and live NYC 360 fabric showcase (29/29 pass).
> - **P1-5 milestone + blind red-team pass (19 Dec 2026):** vocabulary-neutral policy metadata (`domain`, `classification`, `sensitivity`, `authority`), enriched `explain()`/`query_plan` (`join`, `traverses`, `properties`, `scope`), tenant-confined read ACLs on imported/resolved rows, `reader`/`viewer` parity, policy-respecting `entity_claims` & `tool_query_plan`, stricter REST `tenant_gate`, `registry_for_strict`, multi-domain fabric `PDP` (`DomainIDs`), and fail-closed `TRAVERSE`/physical-`JOIN` scope proof (`docs/FABRIC-TASK015-P1-5.md`, `docs/FABRIC-TASK015-P1-5-RED-TEAM.md` — 8 blind findings, 7 fixed, 1 benign note). Evidence: `docs/evidence/p15-redteam-tests.log`, `go test ./...` green, and live NYC 360 fabric showcase (30/30 pass).
> - **P1-2 milestone + blind red-team pass (19 Dec 2026):** `ONT-REL-006/007/008/009`, `ONT-MAP-007` (closing deferred `RG-P11-01`), strict `dangling_policy` (`ignore|warn|reject|defer`) enforced in non-graph, graph/Neo4j imports, and `relink()`; `ontology_diff` & `ontology_edit` (preview with kernel + source checks, CAS publish, full `rename_class` reference rewrite + collision refusal); read-only `source_drift_preview` (impacts, inbound/outbound broken links, uniqueness drift, truncation-aware); no-silent-overwrite rediscovery merge guards; OSSIE `DateTime`/`Json` + governance metadata loss accounting; dbt 1.12 foreign-entity import & hardened `dbt::export` (`docs/FABRIC-TASK015-P1-2.md`, `docs/FABRIC-TASK015-P1-2-RED-TEAM.md` — 15 blind findings, 14 fixed, 1 documented per-container import unit). Evidence: `docs/evidence/p12-redteam-tests.log` (`aikoql-kernel` 60/60, `aikoql-ingestion` 58/58, `aikoql` 158/158), `go test ./...` green, and live NYC 360 fabric showcase (31/31 pass).
> - **P1-6 milestone + blind red-team pass (19 Dec 2026):** bounded Prometheus import/link/run/duration, `aikoql_ontology_active_version`, and semantic query/join counters & durations; `partial_failures` reporting and tenant-scoped `aikoql:connector_run` incomplete markers (closing RT-P14-12 / CON-005); Prometheus label escaping & unknown-tool bucketing; `archive.rs::checked_ledger()` term-ordered sort & `LEDGER` skip; and end-to-end backup/restore proof (`docs/FABRIC-TASK015-P1-6.md`, `docs/FABRIC-TASK015-P1-6-RED-TEAM.md`). Evidence: `docs/evidence/p16-redteam-tests.log` (70/70 targeted Rust tests pass, `aikoql.exe` built exit 0) and live NYC 360 fabric showcase (32/32 pass, incl. `aikoql_p16_prometheus_metrics` 9/9). Single-writer KB/HA/read-replica guidance lives in `docs/SUPPORTED_DEPLOYMENT_MODES.md` and `docs/MRFC-0080-Replication.md`.
> - **P1-1 federated SQL pushdown slice + blind red-team pass (19 Dec 2026):** parameterized, read-only SQL pushdown for single-table `storage: "federated"` mappings on external SQLite and PostgreSQL sources (`sources/federated.rs`, `SqliteConnector::query_table_federated`, `PostgresConnector::query_table_federated`, `semantic_query.rs`). Enforces monotonic phase ordering (`Scan -> Filter* -> Project? -> Sort? -> Limit?`), full-PK selection for stable `KOID`s, `scan_tenant == tenant`, `refuse_hidden_plan`, `property_mask`, `classification`, secret scrubbing, and bounded row/timeout caps (`docs/FABRIC-TASK015-P1-1-FEDERATED.md`, `docs/FABRIC-TASK015-P1-1-FEDERATED-RED-TEAM.md` — 7/7 blind findings fixed). Evidence: `docs/evidence/p11-federated-tests.log` (3/3 passed, `aikoql.exe` built exit 0) and live NYC 360 showcase (32/32 pass).
> - **P1-1 federated hash Join & exact Aggregate + blind red-team pass (19 Dec 2026):** multi-source `federated_hash` `JOIN` (`INNER`/`LEFT`, cross-DB federated-federated and federated-materialized) and `federated_exact` `GROUP BY` + `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` with `i128` overflow check, strict `compare_values`, `-0.0`/`NaN` handling, `authorize_read_object` (`Deny`/ACL), `property_mask_strict` (`mask_in_any_tenant` when `tenant` is `None`), fail-closed truncation, and accurate `mapping_idx`/`left_truncated` provenance (`docs/FABRIC-TASK015-P1-1-FEDERATED-JOIN-AGG.md`, `docs/FABRIC-TASK015-P1-1-FEDERATED-JOIN-AGG-RED-TEAM.md` — 12/12 blind findings fixed). Evidence: `docs/evidence/p11-federated-join-tests.log` (5/5 passed, `aikoql.exe` built exit 0) and live NYC 360 showcase (32/32 pass).
> - **P1-1 all-source federation + materialized-left join + blind red-team pass (19 Dec 2026):** extended parameterized, read-only federated pushdown to **ClickHouse** (`*MergeTree`/stored engines, typed `{pN:Type}` params), **MongoDB** (stored collections only, `$`-injection guard, `covering()` projections, dotted-path retention, SQL three-valued `$ne`), and **Neo4j** (parameterized `$kN`/`$vN` Cypher, strict `elementId`), plus **materialized-left `JOIN` federated-right** execution (`docs/FABRIC-TASK015-P1-1-ALL-SOURCES.md`, `docs/FABRIC-TASK015-P1-1-ALL-SOURCES-RED-TEAM.md` — 12 blind findings, 11 fixed, 1 matches existing runtime contract). Evidence: `docs/evidence/p11-all-sources-federated-tests.log` (6/6 passed, `aikoql.exe` built exit 0) and live NYC 360 showcase (32/32 pass). All 5 built-in source kinds now support federated execution. Remaining roadmap: P2 breadth/UX.
> - **ODCS v3.1.0 / v3.0.0 export + backward-compatible import (`v2.2.x`+) + blind red-team pass (19 Dec 2026):** added `odcs_3_1` (`v3.1.0`) and `odcs_3_0` (`v3.0.0`) JSON/YAML export and proposal-only import (`crates/ingestion/src/interchange/odcs.rs`, `docs/FABRIC-TASK015-ODCS.md`, `docs/FABRIC-TASK015-ODCS-RED-TEAM.md` — 13 blind findings, **13/13 fixed**). Root enforces `additionalProperties: false`; backward-compat import accepts `v3.1.x`, `v3.0.x`, and `v2.2.x` (rejecting `<v2.2.0` and unknown future versions). Evidence: `docs/evidence/odcs-tests.log` (67/67 passed, zero warnings, `aikoql.exe` built exit 0) and live NYC 360 showcase (33/33 pass, incl. `aikoql_odcs_export`: `odcs_3_1` json/yaml `losses=5`, `odcs_3_0` json `losses=9`).
> - **Outer MCP duplicate-key guard + P2 `capability_manifest` enrichment (19 Dec 2026):** added `parse_json_unique_keys` in `protocol.rs` wired across HTTP (`mcp_http.rs`), TCP, and stdio (`transport.rs`) MCP JSON-RPC ingress (closing RT-ODCS-06 across every tool; `protocol::tests` 9/9 passed). Enriched `capability_manifest` (`tools/agent_knowledge.rs`) with caller scope/roles, supported interchange formats & ODCS versions, all 5 federated source kinds & strategies, real `MAX_*` budgets, guarantees, and explicit limitations while keeping `"tools"`/`"groups"` backward-compatible.
> - **P2 hybrid KG retrieval (`entity_related_docs`) + blind red-team pass (19 Dec 2026):** added read-only MCP tool `entity_related_docs` / REST `POST /api/v1/sources/entity-related-docs` bridging structured entity KOs to document KOs via BM25 text search and optional vector ANN + RRF fusion with `provenance`, `index_lag_ms: Option<u64>`, `property_mask_strict` on both entity and document type, opaque `ACCESS_DENIED`, and defense-in-depth `tenant`/`type_name` verification (`docs/FABRIC-TASK015-P2-HYBRID-KG.md`, `docs/FABRIC-TASK015-P2-HYBRID-KG-RED-TEAM.md` — 11 blind findings, 10 fixed). Evidence: `entity_related_docs` + `every_post_route_that_hands_its_body_to_a_tool_is_checked` 2/2 passed and live NYC 360 showcase (35/35 pass).
> - **P2 connectors crate (`aikoql-p2-connectors`, 19 Dec 2026):** added `crates/providers/p2-connectors` with all 8 P2 connector modules (`http_rest`, `mysql` using `mysql 28`, `snowflake` REST v2, `bigquery` REST v2, `databricks` SQL API 2.0, `iceberg_s3` Iceberg REST v1, plus `sqlserver` & `oracle` contracts/discovery SQL) and shared incremental/watermark/CDC cursor contract (`cdc.rs`). Includes env-ref secret scrubbing, `MAX_BODY` (8 MiB) caps, strict identifier guards, and live testing enablement guide (`docs/FABRIC-TASK015-P2-CONNECTORS.md`). Evidence: `cargo test -p aikoql-p2-connectors` 6/6 passed (`0.01s`, zero warnings) + live Docker tests 3/3 passed (`mysql:8.4`, `tabulario/iceberg-rest`, `http_rest`).
> - **DataHub & OpenMetadata interchange + runtime P2 connector catalog (19 Dec 2026):** added `datahub` and `openmetadata` JSON export and proposal-only import (`crates/ingestion/src/interchange/catalog.rs`, wired into `interchange.rs`, `ontology_interchange.rs`, `tool_registry.rs`, `capability_manifest`; `aikoql-ingestion --lib interchange` 69/69 passed, zero warnings). Wired `aikoql-p2-connectors` into `aikoql` runtime (`GET /api/v1/sources/p2-connectors` and `capability_manifest.p2_connectors`).

# AIKOQL next-generation ontology expectations

**Date:** 17 December 2026  
**For:** AIKOQL coder / ontology + MCP + connector teams  
**From:** fabric integration (TASK-015 multi-database NYC 360 showcase)  
**Observed build:** AIKOQL PR #90 `feat/ontology-studio-integration` @ `af851f51`  
**New candidates:** AIKOQL-016 (keyless table row collapse) and AIKOQL-017
(join + field projection rejection) â€” see `docs/aikoql-issues.md`.
(`E:\aikoql-pr90-bin\aikoql-af851f51.exe`, SHA-256
`c483ce95a9b9827b9004a794c2f7dea96eca65ad7d39df658fe984fcfd3a1d9b`)  
**Fabric evidence:** `docs/evidence/multi-db-nyc360-20261217.md` / `.json`
(`scripts/showcase-multi-db-nyc360.ps1`).

## 1. Purpose

The goal is for **AIKOQL + fabric to be the most modern ontology layer for agents**:
an agent should be able to ask what exists, what it means, which rows are the same
entity, how entities across databases relate, what evidence and freshness back a
fact, and what a query will read â€” without hard-coded SQL, table names or guesswork.

This document records:

- what already works well in the current PR #90 build (so it is not re-asked);
- concrete gaps observed while onboarding **four independent NYC databases**
  (311 requests, restaurant inspections, PLUTO tax lots, ZIP PostalArea reference);
- prioritised expectations with acceptance criteria, and a fixture AIKOQL can run.

This is a **requirements and evidence document**, not a replacement for existing
issues (`docs/aikoql-issues.md`) or the PR #90 fix brief. It is intentionally
generic: Indian NDG/CAT vocabulary stays in the fabric, never in AIKOQL Core.

## 2. What already works (observed on PR #90 `af851f51`)

- Runtime source registration (`register_source` / `/api/v1/sources/register`) with
  tenant-scoped `env:`/`file:` allow-lists and connection testing before storage.
- Multi-source discovery: four sources registered and discovered in one session.
- Multi-source ontology preview and publish: `sources: [...]` produced four clean
  classes (`PostalArea`, `PlutoTaxLot`, `RestaurantInspection`,
  `Nyc311ServiceRequest`), four primary-key identities, and accepted four explicit
  cross-source relationship declarations (`zipcode` â†’ PostalArea and `bbl` â†’
  PlutoTaxLot) with `saved: true`, `version: 1`, zero warnings.
- Source-row identity from a declared/PK key: with Socrata row id `row_id` as PK,
  Restaurant Inspections imported **1000/1000** rows; PLUTO **939/939**; 311
  **1000/1000**; PostalArea **221/221**.
- Semantic query with a cross-source join **does work** in the working shape:
  `MATCH Nyc311ServiceRequest JOIN PostalArea ON zipcode == zipcode GROUP BY
  zipcode, COUNT(*) LIMIT 500 RETURN *` matched PostgreSQL exactly (160 groups,
  990 rows); `MATCH RestaurantInspection JOIN PlutoTaxLot ON bbl == bbl LIMIT
  2000 RETURN *` returned 8 rows matching the SQL baseline.
- Row-set mapping provenance is emitted on answers (`granularity: "row_set"`,
  mappings and joins), OSSIE export and bounded review tooling are present, and
  `tools/list` returns 133 tools.

## 3. P0 expectations â€” must fix before agent-grade multi-database ontology

### P0-1. Every imported row must be addressable; never collapse a table without a key

**Observed in TASK-015 (P0-1, AIKOQL-016 candidate):** a PostgreSQL table with no
primary key (`restaurant_inspections`, 1,000 rows) was discovered with an identity
warning (`no column looks like a key`) and imported. The import response reported
`imported: 996, unchanged: 4`, but a semantic query returned **one**
`RestaurantInspection` object. In the PostgreSQL provider `import_table_limited`
builds the KOID with `deterministic_koid(&schema.name, &pk_parts)`; with no key
columns `pk_parts` is empty, so every row gets the same KOID and all but one are
lost. Adding the Socrata system row id `:id` as `row_id` PK fixed it: 1000
objects, all queryable and linkable.

**Expectation:**

1. Never report `imported: N` for rows that are not individually queryable.
2. Either:
   - **refuse the import** of a keyless table with a clear identity error, or
   - use an explicit fallback identity (per-row content hash including all columns,
     or a declared surrogate/event key) and state which identity was used.
3. Support an explicit `identity` declaration per container with:
   - composite business key (e.g. `camis+inspection_date+critical_flag`);
   - source row id (e.g. Socrata `:id`, a surrogate `row_id`);
   - `content_hash` for immutable/event rows when exact duplicates must be
     represented as separate events;
   - conflict policy when a declared key is not unique (fail the container, never
     silently overwrite).
4. Preserve duplicate event rows according to the declared policy; report
   `imported`, `unchanged`, `deduplicated`, and `rejected` separately.
5. Regression test: insert 1,000 rows (including 4 identical rows), import without
   a key (must refuse or preserve 1,000 addressable objects), declare `row_id`
   (must return 1,000 queryable objects), and prove the old single-object collapse
   cannot recur.

### P0-2. Cross-source joins must support projection, limits and multi-hop paths

**Observed in TASK-015 (P0-2):**

- `MATCH RestaurantInspection JOIN PlutoTaxLot ON bbl == bbl LIMIT 2000 RETURN *`
  works and returned all 8 matching rows.
- The same join with a projected return list
  (`RETURN row_id, camis, bbl, critical_flag`) failed with
  `[VALIDATION_ERROR] INVALID_QUERY: Project requires Object input`.
- Fabric's governed query currently exposes a single join; an agent cannot express
  a multi-hop path such as `ServiceRequest â†’ PostalArea â† TaxLot â† Restaurant
  Inspection` as one plan. (AIKOQL has `TRAVERSE` for relationships, but the fabric
  request shape does not expose it and the result shape needs properties/provenance.)

**Expectation:**

1. `RETURN <field>[, <field>...]` works on joined classes and preserves both left
   and joined values with stable names (or a documented `{left:{...}, joined:{...}}`
   projection shape).
2. `JOIN` across classes from different sources works with:
   - `INNER` and `LEFT` semantics exactly matching SQL;
   - `LIMIT` applied **after** join/filter, not before it;
   - `ORDER BY` and `GROUP BY` on left **and** joined properties (or an explicit
     documented refusal with a machine-readable code â€” not a silent empty result);
   - aggregates over joined classes where supported.
3. Expose relationship/path traversal in the standard semantic query path
   (`TRAVERSE` or `JOIN ... VIA <relationship>`), returning hydrated properties,
   relationship type, direction and target provenance.
4. Every result row carries per-mapping provenance for all classes read, including
   joined mappings and the relationship/join path used (`row_set` is acceptable
   until AIKOQL-002 per-row lands).
5. Acceptance test: compare multi-source joined rows, projections, aggregates,
   limits and ordering against PostgreSQL baseline on the four-source NYC fixture.

### P0-3. Agent-ready ontology context API (make the ontology queryable by agents)

For an agent to be intelligent, the ontology must not be a document it has to
guess from. Add first-class, read-only MCP/REST tools with **stable JSON schemas**
and bounded outputs:

- **`ontology_context` / `ontology_summary`** â€” tenant/scope active ontology
  version, namespace, classes, properties, identities, relationships, source
  mappings, metrics/dimensions/terms summary, counts and freshness.
- **`describe_class`** â€” class name, description/terms, property defs (type,
  nullability, unit/currency, allowed values where known), identity key(s),
  source mappings, relationship edges (inbound/outbound names, target classes,
  cardinality), bounded stats, and which source/system owns each property.
- **`relationship_path`** â€” given from-class and to-class (or an entity key), find
  feasible relationship paths; return path names, target classes, keys, join
  conditions, cardinality/confidence, and whether the path is materialized,
  declared or only proposed.
- **`entity_resolve` / `entity_360`** â€” resolve exact keys (single/composite) to
  canonical entities, return claims with source/authority, contradictions/winners,
  relationships, and per-source lineage. Must refuse ambiguous or unapproved
  fuzzy matches; proposals stay separate.
- **`query_plan` / `validate_query` for agents** â€” parse a structured intent or
  AikoQL statement, return the compiled plan, mappings, join path, required source
  permissions, estimated row/dataset scope, and validation errors with stable
  codes. Make `JOIN`/`TRAVERSE` projection requirements explicit before execution.
- **`ontology_search` / term lookup** â€” search classes, properties, aliases
  (`terms`), metrics, and relationship names; return canonical IDs and synonyms.
- **`capability_manifest`** â€” agent-readable tool list with schemas, output bounds,
  required roles, tenant scoping, read/write safety and rate/budget limits
  (`tools/list` exists; schemas and semantic descriptions need to be usable
  without reading source code).

All agent-facing responses should be deterministic JSON, bounded in size, tenant
scoped, and include `ontology_version`, `as_of`/freshness, `sources`, and
`warnings`. They must never leak connection strings or raw secrets.

### P0-4. Canonical entity contract across sources (exact keys first, no silent merges)

The current record layer supports exact-key identities, relationships and
ranked authority for contradictions (validated in `source_multidb.rs`). Make this
a complete, documented agent contract:

1. A stable **canonical entity id** per `(tenant, class, identity-key)` with
   source claims (`source`, `source_row_id`, `mapping`, version/timestamp,
   authority rank).
2. `entity_resolve`/query returns all claims and contradictions; an authority rule
   winner is explicit; equal ranks remain open and claim no value.
3. Crosswalks/aliases are reviewable, versioned objects with evidence; a fuzzy or
   near-spelling match is returned only as a proposal, never merged silently.
4. Re-resolution is idempotent, versioned and auditable; tenant isolation applies
   to canonical entities, relationships and contradiction objects.
5. Acceptance: same account/supplier key appears in two sources with conflicting
   status; entity resolution shows both claims, ranks one winner, leaves a queryable
   contradiction object, and a query by canonical id returns both source lineages.

## 4. P1 expectations â€” make multi-database ontology operationally real

### P1-1. Materialisation, federation and freshness contract

Current multi-database execution imports rows into one KB. That is useful for
bounded reference/canonical data, but an organisation's operational databases are
large and changing. Define per-container storage/execution explicitly:

- `storage: materialized | federated | cached` (with TTL/watermark) in the source
  mapping/ontology, visible in `describe_class` and query provenance;
- source pushdown/federation path for `federated` containers so filters, joins,
  projections and aggregates execute at the source; AIKOQL returns plan + bounded
  rows + lineage rather than copying the database by default;
- per-container `freshness` (`as_of`, last import/run id, lag, truncation/cap) in
  query responses and agent context;
- explicit handling of source changes, schema drift, deleted rows and cap cut-offs
  (never silently report a truncated import as complete);
- align with fabric's federation-gateway architecture: AIKOQL owns semantic
  mapping/plan, the execution plane owns physical execution and returns source/
  table/column/filter/row-count lineage.

### P1-2. Multi-source ontology authoring, review and versioning

The preview/publish API is a good start. Agents and stewards need safe change
control:

- structured edit of classes, properties, mappings, identities, relations,
  assertions and authority ranks (not only raw JSON/YAML);
- draft diff against the active version, base revision/optimistic concurrency,
  review/approval status, rollback and migration semantics for renamed/merged/
  split classes and stored identities;
- relationship validation (domain/range, cardinality, uniqueness, ambiguity,
  cycles, dangling target policy) with actionable diagnostics;
- OSSIE/dbt interchange round-trip for multi-source maps/identities/relationships;
- per-source schema drift preview that does not silently rewrite identities or
  links.

### P1-3. Provenance, evidence and audit for multi-source answers

- Keep `row_set` until AIKOQL-002 per-row mapping identity is implemented, but make
  the row-set block name every source mapping, every joined mapping, the
  relationship/join path, import run/version and source snapshot freshness.
- Optionally return per-row/per-source-row provenance when requested (source,
  source row id, mapping, relationship) with bounded response size.
- Audit ontology publish, identity/relationship approval, import, resolve/rekey and
  query decisions with identifiers only; no row values or secrets.
- Make provenance directly consumable by an agent: structured `evidence` and
  `warnings` arrays, stable error codes, and a `why`/lineage endpoint for an entity.

### P1-4. Event/duplicate/upsert semantics

Restaurant inspections are events (multiple inspections per restaurant, sometimes
identical field values). Define and test:

- explicit event identity or occurrence semantics (source row id, surrogate id,
  or content hash with `allow_duplicates`);
- clear `imported`, `unchanged`, `deduplicated`, `rejected`, `pruned` counts;
- idempotent re-import and prune rules; never collapse events silently and never
  claim "imported N" if queryable objects differ;
- link/relink idempotency (`relinked=0` when edges are unchanged) and clear report
  of dangling/ambiguous/no-value/type-mismatch references.

### P1-5. Policy, scope and tenant integration

AIKOQL does not own NDG/CAT semantics, but it must give the fabric enough to
authorise and prove a multi-source plan:

- query/explain plan returns all mappings and joined/relationship targets
  (source + physical type + class + property names) so the fabric can prove scope;
- least-privilege roles (e.g. `reader`) can execute approved cross-source
  semantic queries when the policy allows; no accidental admin-only requirement
  for normal multi-source reads;
- tenant isolation for source registrations, relationships, canonical entities,
  contradictions and agent-facing context;
- structured policy-relevant metadata (classification hints, sensitivity markers,
  authority/lineage) available for the fabric to consume without hard-coding NDG
  vocabulary in AIKOQL Core;
- support multi-domain plans or explicitly expose domain scope to a composed PDP
  (currently the fabric records `domain_scope` as unenforced in local mode and
  strict PDP needs a multi-domain decision model).

### P1-6. Observability, scale and recovery

- Import/link/query metrics: rows imported/unchanged/pruned/skipped, link
  dangling/ambiguous, import duration, ontology activation/version, query join
  duration and row counts;
- bounded progress/cancel/resume for large imports and fail-fast with actionable
  error per container (no partial silent success);
- documented single-writer KB constraints and a path to multi-instance read
  replicas or federated execution;
- backup/restore/replay proof across ontology, identities, relationships, imported
  objects and canonical resolution state.

## 5. P2 expectations â€” breadth and agent depth

- **Connectors/CDC:** MySQL/MariaDB, SQL Server, Oracle, Snowflake/BigQuery/
  Databricks, S3/Iceberg/Parquet, HTTP/Socrata/REST, and CDC/change-feed or
  incremental sync; per-table filters and projection at discovery/import.
- **Semantic richness for agents:** relationship traversal with properties;
  metric/dimension definitions with lineage and answerability; rules/constraints
  evaluation; contradiction/reconciliation tools; bounded statistical profiles;
  ontology search/terms/synonyms; ISO/industry vocabulary mappings (OSSIE, dbt,
  DataHub/OpenMetadata interchange); stable class/property/relationship IDs.
- **Knowledge graph + hybrid retrieval:** connect imported structured entities to
  AIKOQL document knowledge (`find_similar`/hybrid retrieval) so agents can go
  from an entity (permit, supplier, property) to the policy/audit documents that
  mention it, with provenance and freshness.
- **Agent safety and budgets:** read-only query roles, response-size/token bounds,
  row/column scope metadata, no secret leakage, deterministic errors, and a
  capability manifest that tells an agent exactly what it may call and what it
  cannot do.
- **Studio/UX:** guided multi-source identity/relationship mapping, evidence and
  diff review before publish, result previews with lineage, contradiction and
  entity-360 views.

## 6. Concrete acceptance fixture (TASK-015, reproducible)

Run against PostgreSQL (or SQLite equivalents):

1. Create four separate databases/tables:
   - `src_nyc311.nyc311_service_requests` (PK `unique_key`, `zipcode`, agency,
     complaint_type, status, timestamp);
   - `src_nyc_food.restaurant_inspections` (PK `row_id` from Socrata `:id`;
     `zipcode`, `bbl`, `critical_flag`, timestamp);
   - `src_nyc_pluto.pluto_tax_lots` (PK `bbl`, `zipcode`, yearbuilt, unitsres);
   - `src_nyc_ref.postal_areas` (PK `zipcode`).
2. Register all four at runtime with tenant-scoped env references.
3. Discover all four, preview/publish ontology v1 with:
   - four classes;
   - identities from PKs;
   - relationships: 311.zipcodeâ†’PostalArea.zipcode; food.zipcodeâ†’PostalArea.zipcode;
     pluto.zipcodeâ†’PostalArea.zipcode; food.bblâ†’PlutoTaxLot.bbl.
4. **Activation regression test:** immediately in the same process import targets
   first, then food and 311. Assert relationships are materialized in the same
   process (no restart) and link stats report linked/dangling/no-value/ambiguous/
   type-mismatch. Keep this as a permanent regression test.
5. **P0-1 test:** repeat with a table that has no PK. Assert the import refuses or
   preserves every row via declared identity; never returns one queryable object
   for 1,000 rows.
6. **P0-2 test:** execute and compare to SQL:
   - `RestaurantInspection JOIN PlutoTaxLot ON bbl == bbl` (INNER, LIMIT 2000,
     `RETURN *` and projected `RETURN row_id, camis, bbl, critical_flag`);
   - `Nyc311ServiceRequest JOIN PostalArea ON zipcode == zipcode GROUP BY zipcode,
     COUNT(*)`;
   - a relationship/path traversal and a projection containing joined fields.
7. Resolve a canonical entity with two disagreeing source claims; assert claims,
   authority winner and contradiction object; assert tenant isolation.
8. Call the agent context tools (`ontology_context`, `describe_class`,
   `relationship_path`, `entity_resolve`, `query_plan`) and validate their JSON
   schemas and bounded size.

## 7. Priority summary for the coder

| Priority | Item | Why it matters for agents |
|---|---|---|
| P0 | P0-1 keyless row collapse fix / explicit identity | Invisible data loss makes every downstream answer untrustworthy |
| P0 | P0-2 join projection/limits/aggregates/traverse | Agents need precise, SQL-consistent cross-database answers |
| P0 | P0-3 agent ontology context/tools | Agents need machine-readable meaning, paths, plans and validation |
| P0 | P0-4 canonical entity/contradiction contract | Entity intelligence across databases must be explainable, never guessed |
| P1 | P1-1 materialisation/federation/freshness | Real organisational databases are large and change |
| P1 | P1-2 authoring/review/versioning | Multi-source ontology changes need governance and rollback |
| P1 | P1-3 provenance/evidence/audit | An agent must show why an answer is true |
| P1 | P1-4 event/duplicate/upsert semantics | Event tables must not lose occurrences |
| P1 | P1-5 policy/scope/tenant handshake | The fabric must be able to prove and enforce the multi-source plan |
| P1 | P1-6 observability/scale/recovery | Operable in a real deployment |
| P2 | connectors/CDC, semantic richness, hybrid KG, UX, interchange | Long-term breadth and ecosystem |

## 8. Guardrails (do not compromise)

- No silent row collapse, silent dedupe, silent fuzzy merge, or silent truncation.
- No central copy by default for large/restricted operational data; make
  materialisation an explicit, observable choice.
- Keep government-specific NDG/CAT/medallion vocabulary in the fabric; AIKOQL
  Core stays vocabulary-neutral (ADR-0009).
- Never claim per-row mapping provenance until AIKOQL-002 is implemented; keep the
  honest `row_set` boundary in the meantime.
- Never expose connection strings, credentials or raw row values in agent context,
  provenance, audit or metrics.

