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


- Embedded: `aikoql_sdk::Kernel::open("kb")` — the same opener the server uses
- Tests: `AIKOQL_MCP_BIN=$PWD/target/release/aikoql cargo test -p aikoql-sdk`
- Fuzz (8 libFuzzer targets): `cd fuzz && cargo fuzz run <target>`
- License: AGPL-3.0-only
