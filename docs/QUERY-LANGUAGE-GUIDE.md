# AIKOQL Query Language Guide

> Canonical reference for **Studio Next** and the **AIKOQL documentation website**. Every keyword, clause, and rule in this guide matches the live recursive-descent parser in [`crates/compiler/src/parser/parser.rs`](../crates/compiler/src/parser/parser.rs).

---

## 1. Quickstart (5-Minute Tour)

AIKOQL is a declarative, agent-first knowledge query language over **objects, graph relationships, vector/BM25 search, time travel, and epistemic provenance**.

```aikoql
// 1. Read the first 25 records of a type
MATCH District LIMIT 25 RETURN *

// 2. Filter with equality (==) and double-quoted strings ("...")
MATCH District WHERE state == "Tamil Nadu" LIMIT 50 RETURN district_code, district_name

// 3. Inspect the compiled execution plan instead of running the query
MATCH District WHERE state == "Tamil Nadu" RETURN EXPLAIN

// 4. Create a knowledge object (no JSON braces; use == and commas)
CREATE District district_code == "033", district_name == "Chennai", state == "Tamil Nadu"

// 5. Update and delete by KOID
UPDATE District "<koid>" state == "TN"
DELETE District "<koid>"
```

### Rules that catch SQL/Cypher users by surprise
| Rule | Correct | Wrong |
|---|---|---|
| Equality operator | `==` and `!=` | `=` or `<>` |
| String literals | Double quotes: `"Alice"` | Single quotes: `'Alice'` |
| Clause ordering | Clauses **before** `RETURN`: `MATCH T WHERE x == 1 RETURN *` | `MATCH T RETURN * WHERE x == 1` |
| Pagination | `LIMIT 25 OFFSET 50` (`OFFSET` requires `LIMIT`) | `OFFSET 50` |
| `CREATE` / `UPDATE` syntax | `CREATE Person name == "Alice", age == 30` | `CREATE Person { name: "Alice" }` |
| Temporal ISO strings | Strict UTC, no suffix: `"2026-01-15"` or `"2026-01-15T12:00:00"` | `"2026-01-15T12:00:00Z"` or fractional seconds |
| Trailing semicolon | One optional trailing `;` is accepted | Multiple statements in one call |

---

## 2. Statements Overview

The parser accepts five top-level statements (`AIKOQL1001`–`AIKOQL1999` for syntax errors):

| Statement | Purpose |
|---|---|
| `MATCH` | Read, filter, search, traverse, join, aggregate, time-travel, or explain |
| `CREATE` | Insert a new knowledge object with `key == value` pairs |
| `UPDATE` | Modify properties of an existing object identified by its `"<koid>"` |
| `DELETE` | Delete an object identified by its `"<koid>"` |
| `INGEST` | Read a local filesystem path (note: `EXTRACT`/`BUILD` flags are currently parsed only and ignored during execution) |

---

## 3. `MATCH` Clause Reference

Every `MATCH` starts with `MATCH <entity>` and ends with `RETURN <projection>`. All clauses below must appear **between** `<entity>` and `RETURN`.

### Projections (`RETURN`)
- `RETURN *` — return all accessible fields.
- `RETURN field1, field2` — project only specific fields (recommended for lower decode and payload cost).
- `RETURN EXPLAIN` — return the compiled execution plan (operators, tenant/roles bound into `Scan`, join keys) instead of rows.

### Filtering (`WHERE`, `AND`, `OR`)
Comparison operators: `==`, `!=`, `<`, `>`, `<=`, `>=`. `AND` binds tighter than `OR`; parentheses are supported in boolean expressions.

```aikoql
MATCH Invoice WHERE country == "USA" AND total >= 10 LIMIT 50 RETURN invoice_id, total
MATCH Ticket WHERE status == "open" OR priority == "high" LIMIT 25 RETURN *
```

### Hybrid Vector & Text Search (`SIMILAR TO`)
```aikoql
MATCH Document SIMILAR TO "data retention policy" SCORE BM25 LIMIT 10 RETURN title, summary
MATCH Document SIMILAR TO "district boundaries" USING EMBEDDING LIMIT 10 RETURN *
MATCH Document SIMILAR TO "encryption rotation" SCORE BM25 USING EMBEDDING LIMIT 10 RETURN *
```

### Graph Traversal (`TRAVERSE`)
Follow a relationship edge outward with an optional `DEPTH <n>` (defaults to `1` during lowering):
```aikoql
MATCH Customer WHERE id == "c1" TRAVERSE placed_order DEPTH 2 LIMIT 50 RETURN *
```

### Joins (`JOIN` / `LEFT JOIN`)
Inner join is the default; prefix with `LEFT` for a left outer join. Use canonical property names when querying across federated sources:
```aikoql
MATCH RestaurantInspection JOIN PlutoTaxLot ON bbl == bbl LIMIT 500 RETURN *
MATCH Customer LEFT JOIN Invoice ON customer_id == customer_id LIMIT 100 RETURN *
```

### Grouping & Aggregations (`GROUP BY`)
Supported aggregate functions: `COUNT(*|field)`, `SUM(field)`, `AVG(field)`, `MIN(field)`, `MAX(field)`. **Only `COUNT` accepts `*`.**
```aikoql
MATCH Nyc311ServiceRequest JOIN PostalArea ON zipcode == zipcode GROUP BY zipcode, COUNT(*) LIMIT 500 RETURN *
MATCH Invoice GROUP BY country, COUNT(*), SUM(total) ORDER BY country ASC LIMIT 50 RETURN *
```

### Sorting & Pagination (`ORDER BY`, `LIMIT`, `OFFSET`)
Direction (`ASC` / `DESC`) binds to the key it immediately follows:
```aikoql
MATCH Invoice ORDER BY total DESC, invoice_id ASC LIMIT 25 OFFSET 50 RETURN invoice_id, total
```

### Time Travel & Change History (`AS_OF`, `BETWEEN`, `HISTORICAL`, `CHANGESET`)
At most **one** temporal clause is allowed per `MATCH`. Times accept either **epoch milliseconds** (integer) or a **strict UTC ISO string** (`"YYYY-MM-DD"` or `"YYYY-MM-DDTHH:MM:SS"` — no `Z` suffix, no fractional seconds).

```aikoql
// State at a point in time (wall clock UTC)
MATCH Policy AS_OF "2026-06-01" LIMIT 25 RETURN *
MATCH Policy AS_OF "2026-06-01T12:30:00" LIMIT 25 RETURN *

// State at a journal sequence number
MATCH Policy AS_OF JOURNAL 4200 LIMIT 25 RETURN *

// Versions active inside a window
MATCH Policy BETWEEN "2026-01-01" AND "2026-06-01" LIMIT 50 RETURN *

// Full history across versions
MATCH Policy HISTORICAL LIMIT 100 RETURN *

// Generations committed in the half-open (from, to] window
MATCH Policy CHANGESET BETWEEN 1000 AND 2000 LIMIT 100 RETURN *
```

### Epistemic & Provenance Filters (`EPISTEMIC`, `SOURCE`)
```aikoql
MATCH Claim EPISTEMIC verified, attested LIMIT 50 RETURN *
MATCH Claim SOURCE "ogd-lgd-2026-12" LIMIT 50 RETURN *
```

---

## 4. Write Statements & Ingestion

```aikoql
CREATE <Entity> <prop> == <value>, <prop> == <value>
UPDATE <Entity> "<koid>" <prop> == <value>, <prop> == <value>
DELETE <Entity> "<koid>"
INGEST "<local-file-path>" EXTRACT TABLES EXTRACT ENTITIES BUILD RELATIONSHIPS
```

> **Note:** `INGEST` reads a local filesystem path (`std::fs::read`), not a configured `[[sources]]` entry. The `EXTRACT TABLES`, `EXTRACT ENTITIES`, and `BUILD RELATIONSHIPS` flags are currently parsed into the AST only (no-ops during execution).

---

## 5. Query Optimization Tips

These tips reflect how AIKOQL actually compiles, scans, authorizes, and executes queries:

1. **Always inspect the plan first (`RETURN EXPLAIN`).**
   Verify the compiled `Scan` operator carries the expected `type_name`, `tenant`, and `roles`, and confirm any `JOIN` uses the canonical indexed property on both sides.
2. **Always set a `LIMIT` — and project fields instead of `RETURN *`.**
   Every returned row passes through authorization, optional decryption, and masking. Projecting only required columns (`RETURN district_code, district_name`) reduces decode, allocation, and serialization work significantly.
3. **Prefer exact point lookups and indexed `WHERE` filters over broad scans.**
   AIKOQL's `aikoql-v2` LSM engine is dramatically faster on point reads than on wide filtered scans. Filter by exact indexed keys and avoid unnecessary `OR` chains when a single equality or range predicate suffices.
4. **Filter early with `EPISTEMIC` and `SOURCE` when querying large knowledge graphs.**
   Narrowing epistemic status or source provenance shrinks the candidate set before sorting, joining, or hydrating linked objects.
5. **Keep `TRAVERSE DEPTH` minimal (`DEPTH 1` or `DEPTH 2`).**
   Graph traversal expands exponentially on dense nodes; always pair `TRAVERSE` with a tight `WHERE` seed and a `LIMIT`.
6. **Use `AS_OF JOURNAL <seq>` or a narrow `CHANGESET BETWEEN` for incremental pipelines.**
   `HISTORICAL` scans every revision of matching objects; incremental syncs should track the last journal sequence and query only the `(prev, head]` window.
7. **On federated/governed sources, push down aggregations and verify `MappingUsed`.**
   Aggregate with `GROUP BY ..., COUNT(*)` rather than fetching thousands of raw rows to count client-side. Avoid cross-DB joins without declared identity keys.
8. **Paginate with `LIMIT <n> OFFSET <m>` conservatively.**
   Deep offsets still skip rows after authorization; prefer tighter `WHERE` / temporal windows over walking huge page offsets.
9. **Combine `SIMILAR TO` with structured filters.**
   Use `WHERE` / `EPISTEMIC` / `SOURCE` alongside `SIMILAR TO` so vector or BM25 ranking scores a smaller, already-authorized candidate set.

---

## 6. Common Errors & Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `unexpected character '{'` on `CREATE` | Used JSON/Cypher braces | Use `CREATE Entity key == "val", n == 1` |
| `clauses must come before RETURN` | Put `WHERE`/`LIMIT`/`ORDER BY` after `RETURN` | Move all clauses before `RETURN` |
| `OFFSET requires LIMIT` | Used `OFFSET` without `LIMIT` | Write `LIMIT 25 OFFSET 50` |
| `invalid ISO instant` in `AS_OF` | Included `Z`, `+00:00`, or `.000` | Use `"YYYY-MM-DD"` or `"YYYY-MM-DDTHH:MM:SS"` |
| `only COUNT takes '*'` | Wrote `SUM(*)` or `AVG(*)` | Pass an explicit field name: `SUM(amount)` |
| `HTTP 400` in Fabric Governed Query | Sent raw SQL (`{"sql": ...}`) | Submit structured JSON `{entity, return, datasets, limit}` |

---

## 7. Indexing & Sharding (Verified Status)

Every capability below is verified directly against the workspace test suites (`aikoql-kernel`, `aikoql-vector`, `aikoql-storage-v2`).

### Indexes for Faster Retrieval (maintained asynchronously off the commit path)

| Index Type | Consistency Class | What It Accelerates | Lifecycle / Notes |
|---|---|---|---|
| **Property & Composite Ordered Index** | `SnapshotExact` (verify-gated) | Equality (`==`) and range (`<`, `<=`, `>`, `>=`) filters over single or composite property tuples, including prefix range scans | Checkpointed; feeds CBO range histograms. Only `Ready` indexes answer exact scans. |
| **HNSW Vector ANN (`fast-hnsw`)** | `EventuallyConsistent` | `SIMILAR TO "..." USING EMBEDDING` (cosine similarity) | Model-namespaced (`{model}:{koid_hex}`), different-dimension models coexist, int8 quantized rebuild copy, auto-rebuild past `30%` dead ratio. |
| **Tantivy BM25 Full-Text** | `EventuallyConsistent` | `SIMILAR TO "..." SCORE BM25` | Inverted index flushed once per batch; checkpoint survives restart. |

Index DDL lifecycle: `Declared` → `Building` → `Ready` → `Failed` → `Dropping`.

### Sharding (`aikoql-v2` Storage Layer)

- **What exists today (single-node, verified):**
  - `ShardRouter` + `ShardedDb` (`crates/storage/aikoql-v2/src/shard.rs`): Jump Consistent Hashing over FNV-1a 64-bit hashes, isolated `<root>/shard-NNNN` directories, k-way merge `scan_prefix`, and `reshard()` moving only remapped keys.
  - `ShardReplicaGroup` (`crates/storage/aikoql-v2/src/shard_cluster.rs`): in-process per-shard replication with leader-epoch fencing, majority quorum ack, and catch-up before failover.
  - Measured `scale10_bench` (debug build, 2,000 keys, local devbox baseline): `shards=1` and `shards=8` stay within ~3% read throughput (no cross-shard latency regression).
- **Networked routing (Option A, opt-in):** `aikoql-proxy` (`crates/cluster/proxy`) provides an experimental tenant-routed HTTP proxy across independent shard groups; cross-node distributed consensus / automatic cross-shard joins remain Phase 3 (`docs/first-class-db-roadmap.md`).

