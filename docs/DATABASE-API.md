# Database API — the canonical SDK contract

Phase 0 freeze (D-01, D-02) of the PR #7 multi-language SDK review
(§4, §12). `protocol/api-v1.json` and `protocol/errors.json` are the
machine-readable pins; this document is the prose contract, and
`scripts/check-sdk-compat.sh` fails on any drift between the two.

Contract version: **api_major 1**. Changing the lifecycle, the operation
set, or the error taxonomy is an api_major bump — never a silent edit.

## Lifecycle (§4.1)

| type | what it is |
|---|---|
| Database | the handle to one database: open, config, top-level admin |
| Connection | one transport session to a server: dial, authenticate, close |
| Session | scoped state on a connection: tenant, context, cancellation |
| Transaction | an atomic unit on a session: begin / commit / rollback |
| Statement | a compiled or prepared statement: bind, execute |
| Result | one operation's outcome: status, ids, counts, rows |
| Row | one record with typed field access |

## Operations (§4.2)

| operation | semantics |
|---|---|
| connect | open a connection to a server (TCP or stdio); returns a Connection |
| close | release the connection and every child resource |
| ping | liveness probe; must not require initialization |
| health | structured health: ready flag, version, queue depths |
| remember | persist a knowledge object; returns its KOID |
| get | read one object by KOID |
| update | replace an object (version-checked) |
| delete | tombstone or erase an object |
| execute | run a statement; returns a Result |
| query | run a query; returns a ResultSet |
| prepare | compile a statement once; returns a Statement |
| begin | open a transaction; returns a Transaction |
| commit | commit the open transaction |
| rollback | abort the open transaction |
| batch | atomic multi-operation batch |
| find_similar | vector / hybrid recall |
| relate | add a directed edge between objects |
| traverse | walk edges from a KOID |
| create_schema | register a type schema |
| discover_schema | introspect the registered types |
| create_index | declare and refresh an index |
| drop_index | remove an index |
| explain | query plan without execution |
| trace | lineage of a KOID (versions + events) |
| prove | audit-chain verification |
| backup | snapshot the store |
| restore | restore from a backup |
| metrics | server metrics |

## Streaming (§4.3)

Every SDK defines `query -> ResultSet` and
`query_stream -> Stream<Result>` with cancellation. Streaming is part of
the canonical API, not an SDK-specific extension.

### Stream framing contract (PR 14, SDK-10)

The MCP head result and every notify params share one shape:
`{stream_id: string, chunk: int >= 0, total_chunks: int >= 0, done?: bool,
results: array}`. The head is the first chunk and carries `chunk: 0` plus
`total_chunks`; `total_chunks` of 0 or 1 means the head is the whole
stream (no notify follows); otherwise notifies continue until `done` or
the count. Rows are JSON values, chunked by the server (up to 100 per
chunk).

Every SDK decodes a frame strictly: a non-object frame, a missing or empty
`stream_id`, a non-integer/negative `chunk` or `total_chunks`, a non-array
`results`, or a non-bool `done` is `PROTOCOL_ERROR` — never skipped, never
an empty success. Chunks must arrive in order 0, 1, 2, … (an out-of-order
chunk is `PROTOCOL_ERROR`); frames of other streams are ignored (their
decoder verdicts stay skip-only); non-JSON bytes — and valid-JSON
non-objects — while streaming are `PROTOCOL_ERROR`; transport EOF is a
transport error. `QueryRows`/`query_rows`/`queryRows` yields `StreamRow
{chunk, index, row}` lazily per chunk (no whole-stream buffering) and
refuses `explain` client-side with `INVALID_ARGUMENT`. The typed params
carry `params` on the wire, but the server's stream executor does not
bind `:name` placeholders yet (server-side follow-up); non-streamed
queries bind them.

## Tool registry (SDK-01)

`protocol/tools.json` is the versioned registry artifact: the live
server's full-profile `tools/list` (names, descriptions, input schemas,
sorted by name) with a `sha256` digest over the canonical tools list.
It is generated, never hand-edited:
`(cd crates/sdk/go && go run ./cmd/tool-registry -bin ../../../target/debug/aikoql -out ../../../protocol/tools.json)`
(the `-check` mode fails when the file is stale). Every SDK pins it: a
real-server test compares its own `ListTools` with the artifact and fails
CI when the artifact drifts. SDKs ship curated typed methods for the
canonical Database API; every other tool is called generically with the
artifact as the reference — no blind generated wrappers.

## Retries and idempotency (SDK-08 boundary)

Only `retryable: true` errors may be retried, with backoff; non-retryable
errors are terminal. The SDKs perform exactly one automatic retry: the
NOT_LEADER redirect re-dial. Generic `tools/call` carries no idempotency
key — the server keys only `remember`, `supersede`, `split_entity`, batch
per-op ids and transaction ids — so an unkeyed write must not be retried
blindly. Durable generic dedup is deferred to a server PR (the SDK
surface documents the boundary, it cannot close it).

## Error model (SDK-012)

The frozen taxonomy lives in `protocol/errors.json`: every error carries
`code`, `message`, `retryable`, `suggestion` (and a NOT_LEADER refusal adds
the leader address; there is no `request_id` on the wire — the earlier doc
said there was one, corrected in PR 14). SDKs map protocol errors to their
idiomatic exception type **while preserving the fields** — a mapped error
must never lose its code. Each SDK exports the 15 taxonomy codes as
constants (plus its envelope and local codes) and branches on them, never
on message text.

| code | retryable | meaning |
|---|---|---|
| AUTHENTICATION_FAILED | no | credentials rejected |
| AUTHORIZATION_FAILED | no | principal lacks permission |
| NOT_FOUND | no | object does not exist |
| INVALID_ARGUMENT | no | argument malformed or out of range |
| INVALID_QUERY | no | query failed to compile |
| CONFLICT | no | conflicts with current state |
| VERSION_MISMATCH | no | server older than the SDK minimum |
| TIMEOUT | yes | deadline exceeded |
| CANCELLED | no | cancelled by the caller |
| RESOURCE_EXHAUSTED | yes | server limit reached |
| UNAVAILABLE | yes | server unreachable or not ready |
| INTERNAL | no | server internal error |
| PROTOCOL_ERROR | no | peer violated the protocol |
| DATA_CORRUPTION | no | stored data failed integrity checks |
| UNKNOWN_ONTOLOGY_CONCEPT | no | the query names a type or class the caller cannot see (none exists, or none it may read) |

Retryable codes are the only ones an SDK may retry automatically, and
only with backoff; a retried operation must be safe against
at-least-once execution (idempotency keys for writes).

## Ordinary query provenance (PR 13, server 0.6.0+)

A semantic answer to an ordinary query (REST `/api/aikoql`, the `aikoql` tool) carries a
`provenance` block describing where the rows' mappings came from:

- `granularity: "row_set"` — one record per source row-set the plan scanned, never per-row
  lineage. `schema_version: 1` versions the block's shape.
- `ontology`: the koid, version and semantic version of the ontology whose mappings the plan
  was compiled against (`null` for a bare in-memory registry). A mapping's "version" is its
  ontology's publication version.
- `mappings`: each executed plan's mapping (class, source, physical type, canonical→physical
  names), in plan order. `joins`: the query's own ON keys and kind with the right side's
  mappings under `joined` (absent when the right side is a physical type).
- A raw query, a physical-type query, a TRAVERSE, or a class with no mappings carries no
  `provenance` block; unmapped fields are never assigned fabricated provenance. Streamed,
  native and live rows carry none. `metric_query` answers carry their own `provenance` shape
  (metric digests, rate rows) — a different surface, a different block.
