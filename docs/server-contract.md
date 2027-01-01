# Server Contract

The aikoql standalone database server (P5-M11, ND-11): a plain TCP
listener speaking line-delimited JSON-RPC 2.0, on top of the existing MCP
transport. One frame per line, `\n`-terminated. PG-wire compatibility is
explicitly out of scope.

## Startup

```
aikoql serve <db-path> \
  --listen 127.0.0.1:9090 \
  --tcp-token TOKEN[:TENANT[:ROLE1,ROLE2[,agent=NAME]]] \
  [--request-timeout-secs 30] \
  [--max-connections 64]
```

- `--tcp-token` is required in TCP mode (fail-closed); at least one role per
  token spec. The token is passed as `params.token` to `initialize`. An
  `agent=NAME` entry in the role list is the session's `agent_id` (default
  `tcp-agent`); it is not a role.
- Loopback-only binds. `--request-timeout-secs` (default 30) bounds one
  request's wall-clock execution; `--max-connections` (default 64) caps
  concurrent client connections.

## HTTP listener capacity

Set `[server].max_http_connections` in the server TOML to override the ordinary HTTP admission limit. The default is 32 and the accepted integer range is 1 through 128. REST, Studio, probes, and MCP requests share this listener. Established MCP event streams use a separate limit.

For example, set the following on an instance sized for at least 64 concurrently connecting MCP clients.

```toml
[server]
max_http_connections = 96
```

This controls admitted sockets. Check live memory, request latency, and overload behavior with a representative workload before choosing a production limit. Authentication, rate checks, and timeouts still apply. At capacity, a plaintext connection receives HTTP 503 when possible, and a TLS connection can close before the handshake. Upgrade the server binaries before setting the new key in a shared configuration.

## Methods

- `initialize` — token auth; everything except `ping` is rejected with
  -32001 and the connection dropped until this succeeds.
- `ping` — liveness, no auth required.
- `koql/query` — read-only KOQL: `{"query": "MATCH Node ..."}`. Write
  statements (CREATE/UPDATE/DELETE/INGEST) are rejected with -32602. Runs
  under the request timeout; a timed-out query is cancelled and the client
  gets -32002.
- `koql/execute` — any KOQL statement (writes ack `{koid, version,
  commit_ts}`). Also runs under the request timeout.
- `tools/call` — the MCP tool surface, including the transaction tools
  `txn_begin` / `txn_stage` / `txn_commit` / `txn_rollback`. Transaction
  handles are connection-scoped: a handle opened on one connection is
  invisible on another.
- `shutdown` — graceful shutdown: replies `{"shutting_down": true}`, closes
  the connection (EOF), stops accepting, drains, and the process exits 0.
- `session/init` — the session's identity. `initialize` reports it as
  `_meta.session` and `session/init` as `session`: `agent_id`, `run_id`,
  `tenant`, `roles` and `identity_source` (`token` on a network session: the
  identity its token maps to, which no request can change, so a `session/init`
  naming a tenant, roles or an agent is refused -32602 `INVALID_ARGUMENT`;
  `client` over stdio, set by the caller). A `run_id` that is `""` is refused
  -32602 `INVALID_ARGUMENT` on every transport, as an empty tenant is; each
  refusal is audited once (see error-codes.md, Audit lines).

### Session identity in the SDKs

All five SDKs cache the reported identity and return it from `Identity()`
(Python `identity()`, Rust `identity()`) without a request (corpus surface
`identity`). Each member is read on its own: `agent_id` and `identity_source`
only as strings (else empty), `run_id` and `tenant` only as non-empty strings
(else unset: an empty tenant is no tenant, as the server refuses one), `roles`
as the string members of an array. Every `initialize` replaces the identity:
until it succeeds there is none, so a failed one (a refused token, an RPC
error, a server older than the SDK minimum) leaves none, and one whose result
reports no session leaves none. Each successful `session/init` replaces it; a
refused one leaves it as it was. A reply is late, and never replaces the
identity, when its request was sent before the latest `initialize` or before
the request the current identity came from; the request id, assigned in send
order, is the clock (pinned by a test in each SDK; the corpus cannot express
timing). After a NOT_LEADER redirect the SDK re-runs
`initialize` on the leader, so the identity is the leader's report and a
`run_id` set with `session/init` on the old server is not carried over. The
returned identity is a copy (Java: an immutable record), safe to read from any
thread.

### Tool listing in the SDKs

All five SDKs list tools by following `tools/list` pages (corpus surface
`tools_page`). The first page is asked for with no cursor. A `nextCursor` that
is absent, `null` or `""` ends the listing (`""` cannot name a position, since
the first page is asked for with none); any other string, whitespace included,
is opaque and sent back exactly as received. A cursor already sent, more than
256 pages, or a malformed page is an `INTERNAL` error raised before another
request. Tools are returned in server order, duplicates kept; a preflight check
treats the names as a set and calls no tool. The server sends one page today
and never a `nextCursor`.

## Lifecycle

- **Graceful shutdown**: after the `shutdown` ack the accept loop stops, all
  in-flight queries are cancelled, open connections are closed as their
  handlers notice the flag, and the server exits zero. Acknowledged writes
  are durable before the ack (the kernel contract).
- **Drain**: shutdown cancels every in-flight query and then actively
  closes every remaining socket (`shutdown(Both)`), which wakes handlers
  blocked reading — connections close promptly rather than waiting for
  their next frame. The wait is still bounded by `request_timeout_secs` as
  a backstop: the process never hangs forever.
- **Request timeout = response deadline**: each `koql/*` request runs in a
  worker thread; the handler waits `request_timeout_secs`, then cancels the
  worker and replies -32002 — the deadline is a response contract, not a
  kill switch. The synchronous interpreter cannot be force-killed
  mid-query, so a non-parking query finishes on its own after cancellation;
  the caller is already gone.
- **Connection limit (CAS admission)**: `max_connections` is a hard bound,
  not a check-then-act estimate — each handler RESERVES its slot with a
  compare-and-swap on connect (the P0-04 admission pattern), so a burst of
  simultaneous accepts can never push the served count over the cap
  (sv012). The overflowing connection receives a -32000 frame and is
  dropped without ever counting (sv003 pins the frame-before-drop order).
- **Frames are capped at 1 MiB**: an oversized inbound line drops the
  connection instead of growing unbounded. (Inbound only — responses carry
  the complete result, see resource governance.)

## Query resource governance (PR6 P1-09/P1-10)

The v1 query path is honest about its bounds — each line below is the
product contract, not an aspiration:

- **Memory budget: none — full materialization.** `koql/*` executes the
  plan and materializes the complete result (`Vec<KnowledgeObject>`) before
  the first row is written to the client. The bound on a query's memory is
  the size of its result; clients bound it at the query level (LIMIT,
  TRAVERSE DEPTH, filter selectivity).
- **Spill: strategy only, no shipped machinery.** Aggregates (GROUP BY)
  build their group table in memory. The partitioned-hash spill strategy is
  documented (P5-M5); the executor does not spill — a query whose group
  table exceeds RSS fails the process rather than degrades. Plan aggregates
  accordingly until spill ships.
- **Row limit: none.** The server returns each query's complete result in
  one response frame; results are never truncated or paged.
- **Timeout = response deadline.** `request_timeout_secs` bounds the wait
  for the response (see Lifecycle); the deadline fires -32002 and the
  caller proceeds.
- **Cancellation is cooperative.** Shutdown drain, client disconnect, and
  timeout all cancel the query's token; the synchronous interpreter
  finishes its current operation and observes the cancellation at the next
  park point.

## Crash windows (test hooks)

- `AIKOQL_QUERY_PARK=armed` — the FIRST `koql/query` (not `koql/execute`,
  and one-shot per process) parks before execution: it writes the
  `AIKOQL_QUERY_PARK_MARKER` file and spins until its cancellation token is
  cancelled (request timeout, shutdown drain, or client disconnect
  followed by the timeout). Later queries get normal service — a cancelled
  parked query never poisons the next client.
- `AIKOQL_QUERY_EXIT_MARKER` — written only by a query that parked AND was
  cancelled, immediately before execution resumes. Suites use it to prove
  cancellation reached the worker.
