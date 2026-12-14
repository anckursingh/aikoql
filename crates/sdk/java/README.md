# aikoql-client — Java SDK

The first-party Java client for the [aikoql](https://github.com/anckursingh/aikoql) knowledge database: the canonical Database API (remember, get, query, traverse, hybrid search, context compile, prepare/execute) over the MCP transport. Zero runtime dependencies, hand-rolled JSON, JDK 17+.

```java
import com.aikoql.client.AikoqlClient;
import com.aikoql.client.Connection;

Connection conn = AikoqlClient.dial("127.0.0.1:9090").withToken("s3cret");
// a server started with --tls-cert/--tls-key (SSLContext.getDefault() for a public CA):
// AikoqlClient.dial("db.internal:9090", sslContextTrustingYourCa).withToken("s3cret");
ResultSet rows = conn.query("MATCH person RETURN *");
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


- Tests: `mvn test` (real-server conformance honors `AIKOQL_MCP_BIN`)
- Fuzz smokes (7 Jazzer targets): `bash jazzer-smoke.sh` (`AIKOQL_JAZZER_SECONDS` for a bigger budget)
- License: AGPL-3.0-only
