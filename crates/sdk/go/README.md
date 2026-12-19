# aikoql — Go SDK

The first-party Go client for the [aikoql](https://github.com/anckursingh/aikoql) knowledge database: the canonical Database API (remember, get, query, traverse, hybrid search, prepare/execute) over the MCP transport, with a pooled client and stdio dialing.

```go
import "github.com/anckursingh/aikoql/crates/sdk/go"

client, err := aikoql.Dial(ctx, "127.0.0.1:9090", aikoql.WithToken("s3cret"))
defer client.Close()
// a server started with --tls-cert/--tls-key (nil RootCAs: the system roots):
// aikoql.Dial(ctx, "db.internal:9090", aikoql.WithToken("s3cret"),
//     aikoql.WithTLS(&tls.Config{RootCAs: pool}))
```

`DialStdio` spawns and talks to an `aikoql` binary directly (the docker `-i` contract). The [web-service example](examples/web-service) is the "other application" proof: an HTTP API on top of one pooled client.

**Errors.** `CallTool` (and every typed method) returns the tool's data on success, and an `*McpError` when the server reports a failure. The server's `isError` flag decides which; a successful answer is returned whole even when its own fields are named `ok`, `data` or `error`. An empty answer such as `{"results":[]}` is a success, never an error. `McpError.Code` is the application code (`Code*` constants), `RPCCode` the JSON-RPC number for a protocol-level refusal (0 for a tool failure), and `Raw` the failed tool's answer text exactly as sent (a `string`; `""` for an error that is not a tool failure). How a `tools/call` result is read — content blocks, `isError`, malformed answers — is the same in all five SDKs: see `docs/error-codes.md`. Branch on `Code`, never on `Message`. Only `Retryable` errors may be retried (with backoff); non-retryable errors are terminal, and writes need per-tool idempotency keys.

**Identity.** `Identity()` returns the session identity the server reported at `Initialize` (and after `SessionInit`): agent, run, tenant, roles and `Source`. Over TCP the identity is the one the `--tcp-token` maps to (`Source == "token"`); a client cannot change it, and `SessionInit` with a tenant, roles or agent is refused with `INVALID_ARGUMENT`. Over stdio it is the caller's own (`Source == "client"`), set with `SessionInit`. `Identity()` makes no request and returns a copy. Every `Initialize` replaces it — a failed one leaves `nil` — a late `SessionInit` reply (its request sent before the latest `Initialize`) never restores an older one, and after a NOT_LEADER redirect it is the leader's report (a `RunID` set with `SessionInit` is not carried over). `Tenant` and `RunID` are `""` when unset; the same rules hold in all five SDKs (`docs/server-contract.md`).

**Capabilities.** `ListTools` returns the tools the server lists for this session (name, description, input JSON Schema), following `nextCursor` across pages; a cursor that repeats, a listing longer than 256 pages, or a malformed page is an `INTERNAL` error. A `nextCursor` that is absent, `null` or `""` ends the listing (the first page is asked for with no cursor, so `""` cannot name a position); any other string, whitespace included, is opaque and sent back exactly as received. The same rule holds in all five SDKs (corpus surface `tools_page`). A server without `tools/list` answers an `*McpError` with `RPCCode == RPCMethodNotFound`, never an empty list. `Preflight(ctx, "remember", "get")` returns the names the server does not list, in the order asked, and calls none of them. A server running the core tool profile does not list tools outside its groups (they can still be called).

**Pool.** `NewPool(PoolConfig)` returns `(*Pool, error)`: a config with a nil `Factory`, a negative `MaxConns`, `MinIdle` above the effective `MaxConns`, or any negative `AcquireTimeout`/`IdleTimeout`/`MaxLifetime`/`HealthCheckInterval` is refused with `*McpError` `Code == CodeInvalidArgument` — never a panic. Zero values keep the documented defaults (`MaxConns` 10, timeouts 30s/60s/1h/30s; `MinIdle` 0).

**Schema.** `DiscoverSchema` returns a typed `*SchemaProfile` (`Types`, `TypeInfo[type].Count`, `TotalTypes`, `Raw` the exact payload); a malformed answer is an `*McpError`, never a partial profile.


**Schema.** `DiscoverSchema` returns a typed `*SchemaProfile` (`Types`, `TypeInfo[type].Count`, `TotalTypes`, `Raw` the exact payload); a malformed answer is an `*McpError`, never a partial profile.


**Query.** `Query(QueryParams{Query, Params, Subject, Mode, Explain})` is the canonical typed query (SDK-05/06): `Mode` is `QueryModeSemantic`/`QueryModeRaw`, `Explain` returns a plan with no rows. Invalid values are `CodeInvalidArgument` client-side. When `Mode`/`Explain` is used, the SDK probes `tools/list` once per client and refuses a server whose `aikoql` schema lacks the option with `CodeVersionMismatch` — no query is sent; plain queries never probe (old servers keep working). `Subject` is the ACL calling principal only; the SDK never sends tenant/roles/agent_id (over TCP the token's identity is forced).


**Stream.** `QueryRows(ctx, QueryParams, func(StreamRow) error)` yields decoded `StreamRow{Chunk, Index, Row}` lazily in chunk order (nothing buffered beyond the current chunk); an empty stream yields nothing; malformed frames are `CodeProtocolError`, never skipped.


**Typed helpers vs `CallTool`.** The curated typed methods (remember/get/query/QueryRows/traverse/hybrid search/prepare/DiscoverSchema/Relate/Decide/health/metrics/ListTools/Preflight/Identity …) cover the canonical Database API; every other tool is called through `CallTool` with `protocol/tools.json` (the versioned registry artifact generated from the live server — see `go run ./cmd/tool-registry -bin ../../../target/debug/aikoql -check -out ../../../protocol/tools.json`).


**Retries and idempotency.** Only `Retryable` errors may be retried (with backoff); the one automatic retry the SDK performs is the NOT_LEADER redirect re-dial. Generic `CallTool` calls have no idempotency key — the server keys only `remember`, `supersede`, `split_entity`, batch per-op and transaction ids — so an unkeyed write must not be retried blindly (SDK-08 boundary).

**Runtime sources.** `SourceRegister`, `SourceUpdate`, `SourceRemove` and `SourceList` call the admin-only `source_*` tools. A connection is a reference, `env:NAME` or `file:/path`: a literal connection string is refused `INVALID_ARGUMENT` before anything is sent, and the error does not repeat it. `SourceParams.ClearDatabase` (update only) clears the stored database. Removing a source the scope's active ontology still maps is `FAILED_PRECONDITION`. The same calls exist in every SDK (Python `source_register`, TypeScript `sourceRegister`, Java `sourceRegister`, Rust `source_register`), pinned by the corpus surface `source_args`.

- Tests: `AIKOQL_MCP_BIN=$PWD/target/release/aikoql go test -v ./...`
- Fuzz smokes (8 targets): `go test -fuzz '^Fuzz' -fuzztime 5s .` (one target at a time)
- License: AGPL-3.0-only
