# aikoql — Rust SDK

The reference implementation of the canonical Database API for [aikoql](https://github.com/anckursingh/aikoql): embedded mode (`open_engine` + `Kernel::open`) and remote mode over both the MCP transport and the native framed binary protocol.

```rust
use aikoql_sdk::Client;

let client = Client::dial("127.0.0.1:9090").await?.with_token("s3cret");
client.initialize().await?;
// native transport (--native-port):
let native = Client::connect_native("127.0.0.1:9091").await?;
// a server started with --tls-cert/--tls-key (Tls::public() for a public CA):
let tls = aikoql_sdk::Tls::with_ca(&std::fs::read("ca.pem")?)?;
let secure = Client::dial_tls("db.internal:9090", &tls).await?.with_token("s3cret");
```

**Errors.** `McpError.code` branches on the exported `aikoql_sdk::codes` constants (the 15 `protocol/errors.json` taxonomy codes plus envelope/local codes, each matching its string exactly). Only `retryable == true` errors may be retried, with backoff; writes need per-tool idempotency keys.

**Schema.** `discover_schema()` returns a typed `SchemaProfile` (`types`, `type_info[type].count`, `total_types`, `raw` the exact payload); a malformed answer is an error, never a partial profile.


**Query.** `query(QueryParams)` is the canonical typed query (SDK-05/06): `mode` is `QueryMode::Semantic`/`QueryMode::Raw`, `explain: true` returns a plan with no rows. Invalid values are `INVALID_ARGUMENT` client-side. With `mode`/`explain`, the SDK probes `list_tools` once per client and refuses a server whose `aikoql` schema lacks the option with `VERSION_MISMATCH` — no query is sent; plain queries never probe. Native transport: `Mode` rides the tool args (`query()` on the EXECUTE frame, `query_rows` on the stream QUERY frame), `Explain` is refused (no native explain frame). `subject` is the ACL calling principal only; the SDK never sends tenant/roles/agent_id.


**Stream.** `query_rows(QueryParams)` streams `Result<StreamRow, Error>` in chunk order (bounded channel); an empty stream completes; malformed frames are `PROTOCOL_ERROR`; native transport included.


**Typed helpers vs `call_tool`.** The curated typed methods (remember/get/query/query_rows/discover_schema …) cover the canonical Database API; every other tool is called through `call_tool` with `protocol/tools.json` (the versioned registry artifact generated from the live server).


**Retries and idempotency.** Only `retryable` errors may be retried (with backoff); the one automatic retry the SDK performs is the NOT_LEADER redirect re-dial. Generic `call_tool` calls have no idempotency key — the server keys only `remember`, `supersede`, `split_entity`, batch per-op and transaction ids — so an unkeyed write must not be retried blindly (SDK-08 boundary).

- Embedded: `aikoql_sdk::Kernel::open("kb")` — the same opener the server uses
- Tests: `AIKOQL_MCP_BIN=$PWD/target/release/aikoql cargo test -p aikoql-sdk`
- Fuzz (8 libFuzzer targets): `cd fuzz && cargo fuzz run <target>`
- License: AGPL-3.0-only
