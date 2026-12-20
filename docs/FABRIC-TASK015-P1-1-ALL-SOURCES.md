# TASK-015 P1-1 — federated pushdown across all 5 sources + materialized-left join

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** completes federated pushdown for **every** built-in source kind (`sqlite`, `postgres`, `clickhouse`, `mongodb`, `neo4j`) plus **materialized-left `JOIN` federated-right**.

## What changed
- **ClickHouse** (`crates/providers/clickhouse/src/lib.rs`): added `ClickHouseConnector::query_table_federated`:
  - Stored-table engine allow-list (`*MergeTree`, `Memory`, `Log`, `TinyLog`, `StripeLog`; refuses views/integration engines).
  - Typed HTTP query parameters `{pN:Type}`, `{db:Identifier}.{t:Identifier}`, `quote_ident`, `readonly=1`, `FINAL` for replacing engines.
  - Always includes plain `sorting_key` columns for stable `KOID`s and falls back to `content_identity` when any sorting key is an expression.
- **MongoDB** (`crates/providers/mongodb/src/lib.rs`): added `MongoConnector::query_collection_federated`:
  - Refuses views/system collections (`CollectionType::Collection | Timeseries`).
  - Rejects `$`-prefixed operator injection, empty segments, and NUL bytes in field paths.
  - Typed BSON filters with SQL three-valued semantics for non-null `$ne`, `covering()` projection deduplication, nested dotted-path retention, `_id` preservation for `KOID`s, and bounded `drain_documents`.
- **Neo4j** (`crates/providers/neo4j/src/lib.rs`): added `Neo4jConnector::query_nodes_federated`:
  - Label quoted via `quote_label`; every property name and literal value passed as Cypher `$param` (`n[$kN]`).
  - Refuses missing/non-string `elementId(n)` and avoids overwriting an existing `"labels"` property.
- **Dispatch & materialized-left join** (`crates/services/api/mcp/src/sources/federated.rs`, `semantic_query.rs`):
  - Dispatches all 5 `SourceKind`s through `GATE.run(timeout, ...)` with secret scrubbing, `refuse_hidden_plan`, `authorize_read_object`, `property_mask_strict`, and `mapping.classification`.
  - Executes materialized-left `JOIN` federated-right (kernel left scan + federated right pushdown via `federated_hash`) and guards against `mapping: None` without panicking.
  - Normalizes `GROUP BY` keys with `value_key` (`-0.0` → `0.0`).

## Evidence
- Test & build log: `docs/evidence/p11-all-sources-federated-tests.log` (6/6 passed, `aikoql.exe` built exit 0).
- Blind red-team report: `docs/FABRIC-TASK015-P1-1-ALL-SOURCES-RED-TEAM.md` (12 findings: 11 fixed, 1 matches existing runtime contract).
- Live four-database NYC 360 showcase: `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p11-all.md` / `.json` — **32 passed, 0 failed**.
