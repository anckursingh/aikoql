# @aikoql/client — TypeScript SDK

The first-party TypeScript client for the [aikoql](https://github.com/anckursingh/aikoql) knowledge database: the canonical Database API (remember, get, query, traverse, hybrid search, prepare/execute) over the MCP transport, with async/await, `AsyncIterable` streaming, `AbortSignal` cancellation, and a connection pool. Zero runtime dependencies.

```ts
import { Client } from "@aikoql/client";

const client = (await Client.dial("127.0.0.1:9090")).withToken("s3cret");
// a server started with --tls-cert/--tls-key ({} for a public CA):
// await Client.dial("db.internal:9090", { tls: { ca: readFileSync("ca.pem") } })
await client.remember({ type_name: "person", properties: { name: "ada" } });
for await (const row of client.queryStream("MATCH person RETURN *")) { /* ... */ }
await client.close();
```

```bash
npm install @aikoql/client
```

**Pool.** `new Pool(cfg)` validates its config at the constructor and throws `McpError` with `code === "INVALID_ARGUMENT"` for a missing or non-function `factory`, `maxConns < 1` (non-integer included), `minIdle < 0` or above `maxConns`, and any negative, `NaN` or infinite `acquireTimeoutMs`/`idleTimeoutMs`/`maxLifetimeMs`/`healthCheckIntervalMs` — never a `TypeError`, never a silent retry loop. Omitted values keep the documented defaults (health-check `0` pings every borrow).

**Errors.** `McpError.code` branches on the exported `ErrorCodes` constants (the 15 `protocol/errors.json` taxonomy codes plus envelope/local codes, each matching its string exactly). Only `retryable` errors may be retried (with backoff); non-retryable errors are terminal, and writes need per-tool idempotency keys.

**Schema.** `discoverSchema()` returns a typed `SchemaProfile` (`types`, `typeInfo[type].count`, `totalTypes`, `raw` the exact payload); a malformed answer throws `McpError`, never a partial profile.


**Query.** `query(QueryParams)` is the canonical typed query (SDK-05/06): `mode` is `QueryMode.Semantic`/`QueryMode.Raw`, `explain: true` returns a plan with no rows. Invalid values throw `McpError(INVALID_ARGUMENT)` client-side. With `mode`/`explain`, the SDK probes `tools/list` once per client and refuses a server whose `aikoql` schema lacks the option with `VERSION_MISMATCH` — no query is sent; plain queries never probe. `subject` is the ACL calling principal only; the SDK never sends tenant/roles/agent_id (over TCP the token's identity is forced).


**Stream.** `queryRows(p, {signal})` is an async generator of `StreamRow {chunk, index, row}` in chunk order; an empty stream ends immediately; malformed frames throw `McpError(PROTOCOL_ERROR)`; `AbortSignal` cancels.


**Typed helpers vs `callTool`.** The curated typed methods (remember/get/query/queryRows/discoverSchema/agent …) cover the canonical Database API; every other tool is called through `callTool` with `protocol/tools.json` (the versioned registry artifact generated from the live server).


**Retries and idempotency.** Only `retryable` errors may be retried (with backoff); the one automatic retry the SDK performs is the NOT_LEADER redirect re-dial. Generic `callTool` calls have no idempotency key — the server keys only `remember`, `supersede`, `split_entity`, batch per-op and transaction ids — so an unkeyed write must not be retried blindly (SDK-08 boundary).

- Runs on Node ≥ 24 (native type-stripping) with a browser-compatible core
- Tests: `AIKOQL_MCP_BIN=$PWD/target/release/aikoql node --test tests/`
- License: AGPL-3.0-only
