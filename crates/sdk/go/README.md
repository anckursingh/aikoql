# aikoql — Go SDK

The first-party Go client for the [aikoql](https://github.com/anckursingh/aikoql) knowledge database: the canonical Database API (remember, get, query, traverse, hybrid search, context compile, prepare/execute) over the MCP transport, with a pooled client and stdio dialing.

```go
import "github.com/anckursingh/aikoql/crates/sdk/go"

client, err := aikoql.Dial(ctx, "127.0.0.1:9090", aikoql.WithToken("s3cret"))
defer client.Close()
// a server started with --tls-cert/--tls-key (nil RootCAs: the system roots):
// aikoql.Dial(ctx, "db.internal:9090", aikoql.WithToken("s3cret"),
//     aikoql.WithTLS(&tls.Config{RootCAs: pool}))
```

`DialStdio` spawns and talks to an `aikoql` binary directly (the docker `-i` contract). The [web-service example](examples/web-service) is the "other application" proof: an HTTP API on top of one pooled client.

**Errors.** `CallTool` (and every typed method) returns the tool's data on success, and an `*McpError` when the server reports a failure. The server's `isError` flag decides which; a successful answer is returned whole even when its own fields are named `ok`, `data` or `error`. An empty answer such as `{"results":[]}` is a success, never an error. `McpError.Code` is the application code (`Code*` constants), `RPCCode` the JSON-RPC number for a protocol-level refusal (0 for a tool failure), and `Raw` the failed tool's answer text as sent. Branch on `Code`, never on `Message`.

**Identity.** `Identity()` returns the session identity the server reported at `Initialize` (and after `SessionInit`): agent, run, tenant, roles and `Source`. Over TCP the identity is the one the `--tcp-token` maps to (`Source == "token"`); a client cannot change it, and `SessionInit` with a tenant, roles or agent is refused with `INVALID_ARGUMENT`. Over stdio it is the caller's own (`Source == "client"`), set with `SessionInit`. `Identity()` makes no request.

**Capabilities.** `ListTools` returns the tools the server lists for this session (name, description, input JSON Schema), following `nextCursor` across pages; a cursor that repeats, a listing longer than 256 pages, or a malformed page is an `INTERNAL` error. A server without `tools/list` answers an `*McpError` with `RPCCode == RPCMethodNotFound`, never an empty list. `Preflight(ctx, "remember", "get")` returns the names the server does not list, in the order asked, and calls none of them. A server running the core tool profile does not list tools outside its groups (they can still be called).

**Runtime sources.** `SourceRegister`, `SourceUpdate`, `SourceRemove` and `SourceList` call the admin-only `source_*` tools. A connection is a reference, `env:NAME` or `file:/path`: a literal connection string is refused `INVALID_ARGUMENT` before anything is sent, and the error does not repeat it. `SourceParams.ClearDatabase` (update only) clears the stored database. Removing a source the scope's active ontology still maps is `FAILED_PRECONDITION`. The same calls exist in every SDK (Python `source_register`, TypeScript `sourceRegister`, Java `sourceRegister`, Rust `source_register`), pinned by the corpus surface `source_args`.

- Tests: `AIKOQL_MCP_BIN=$PWD/target/release/aikoql go test -v ./...`
- Fuzz smokes (8 targets): `go test -fuzz '^Fuzz' -fuzztime 5s .` (one target at a time)
- License: AGPL-3.0-only
