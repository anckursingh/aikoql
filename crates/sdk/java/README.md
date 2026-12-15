# aikoql-client — Java SDK

The first-party Java client for the [aikoql](https://github.com/anckursingh/aikoql) knowledge database: the canonical Database API (remember, get, query, traverse, hybrid search, prepare/execute) over the MCP transport. Zero runtime dependencies, hand-rolled JSON, JDK 17+.

```java
import com.aikoql.client.AikoqlClient;
import com.aikoql.client.Connection;

Connection conn = AikoqlClient.dial("127.0.0.1:9090").withToken("s3cret");
// a server started with --tls-cert/--tls-key (SSLContext.getDefault() for a public CA):
// AikoqlClient.dial("db.internal:9090", sslContextTrustingYourCa).withToken("s3cret");
Json.Value rows = conn.query(new QueryParams("MATCH person RETURN *"), dl);
```

```xml
<dependency>
  <groupId>com.aikoql</groupId>
  <artifactId>aikoql-client</artifactId>
  <version>0.5.2</version>
</dependency>
```

**Errors.** `AikoqlException.getCode()` branches on the exported `ErrorCodes` constants (the 15 `protocol/errors.json` taxonomy codes plus envelope/local codes, each matching its string exactly). Only `retryable()` errors may be retried, with backoff; writes need per-tool idempotency keys.

**Schema.** `discoverSchema(dl)` returns a typed `SchemaProfile` (`types()`, `typeInfo().get(t).count()`, `totalTypes()`, `raw()` the exact payload); a malformed answer is an `AikoqlException`, never a partial profile.


**Query.** `query(QueryParams, dl)` is the canonical typed query (SDK-05/06): `mode` is `QueryMode.SEMANTIC`/`QueryMode.RAW`, `explain` returns a plan with no rows. Invalid values are `INVALID_ARGUMENT` client-side. With `mode`/`explain`, the SDK probes `listTools` once per connection and refuses a server whose `aikoql` schema lacks the option with `VERSION_MISMATCH` — no query is sent; plain queries never probe. `subject` is the ACL calling principal only; the SDK never sends tenant/roles/agent_id (over TCP the token's identity is forced).


**Stream.** `queryRows(QueryParams, dl)` implements `Iterator<StreamRow>` / `AutoCloseable`; an empty stream ends immediately (the `ResultSet` empty-stream hang is fixed); malformed frames are `AikoqlException(PROTOCOL_ERROR)`.


**Typed helpers vs `callTool`.** The curated typed methods (remember/get/query/queryRows/discoverSchema …) cover the canonical Database API; every other tool is called through `callTool` with `protocol/tools.json` (the versioned registry artifact generated from the live server).


**Retries and idempotency.** Only `retryable()` errors may be retried (with backoff); the one automatic retry the SDK performs is the NOT_LEADER redirect re-dial. Generic `callTool` calls have no idempotency key — the server keys only `remember`, `supersede`, `split_entity`, batch per-op and transaction ids — so an unkeyed write must not be retried blindly (SDK-08 boundary).

- Tests: `mvn test` (real-server conformance honors `AIKOQL_MCP_BIN`)
- Fuzz smokes (7 Jazzer targets): `bash jazzer-smoke.sh` (`AIKOQL_JAZZER_SECONDS` for a bigger budget)
- License: AGPL-3.0-only
