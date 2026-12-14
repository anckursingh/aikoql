# aikoql — Python SDK

The first-party Python client for the [aikoql](https://github.com/anckursingh/aikoql) knowledge database: the canonical Database API (remember, get, query, traverse, hybrid search, prepare/execute) over the MCP transport, plus a connection pool, prepared statements, and a CrewAI memory adapter.

```python
from aikoql import McpClient, Pool, QueryParams

client = McpClient("127.0.0.1", 9090, token="s3cret")
client.connect()
# a server started with --tls-cert/--tls-key (omit cafile= for a public CA):
# McpClient("db.internal", 9090, token="s3cret",
#           tls=ssl.create_default_context(cafile="ca.pem"))
client.remember("person", {"name": "ada"})
print(client.query(QueryParams(query="MATCH person RETURN *")))
```

```bash
pip install aikoql
```

**Errors.** A failed call raises `McpError`. `code` is always a string: the server's application code (`INVALID_ARGUMENT`, `ACCESS_DENIED`, ...), else the JSON-RPC protocol number in decimal (`"-32601"`), else `INTERNAL`. `rpc_code` is the protocol number as an `int` (0 when there is none). A protocol number counts only when the frame's `error.code` is a JSON integer within ±(2**53-1); the full rule is in `docs/error-codes.md`. Before this release `code` was an `int` for a protocol error with no application code; compare `rpc_code` instead. Every taxonomy code is exported as a `CODE_*` constant (from `aikoql`); branch on those, never on message text. Only `retryable` errors may be retried (with backoff); non-retryable errors are terminal, and writes need per-tool idempotency keys.

**Pool.** `Pool(factory, ...)` validates its config at the constructor and raises `McpError` with `code == "INVALID_ARGUMENT"` for a non-callable `factory`, `max_connections < 1`, `min_idle < 0` or above `max_connections`, and any negative, `NaN` or infinite `acquire_timeout`/`idle_timeout`/`max_lifetime`/`health_check_interval` — never a silent retry loop. Zero keeps each argument's documented meaning (health-check `0` pings every borrow).

**Threads.** One `McpClient` is one connection and is not safe for concurrent calls from several threads: use one client per thread. `identity()` may be read from any thread.

**Schema.** `discover_schema()` returns a typed `SchemaProfile` (`types`, `type_info[type].count`, `total_types`, `raw` the exact payload); a malformed answer raises `McpError`, never a partial profile.


**Query.** `query(QueryParams(query, params, subject, mode, explain))` is the canonical typed query (SDK-05/06): `mode` is `QueryMode.SEMANTIC`/`QueryMode.RAW`, `explain=True` returns a plan with no rows. Invalid values raise `McpError(INVALID_ARGUMENT)` client-side. With `mode`/`explain`, the SDK probes `list_tools` once per client and refuses a server whose `aikoql` schema lacks the option with `VERSION_MISMATCH` — no query is sent; plain queries never probe. `subject` is the ACL calling principal only; the SDK never sends tenant/roles/agent_id (over TCP the token's identity is forced).


**Stream.** `query_rows(QueryParams)` yields `StreamRow(chunk, index, row)` lazily in chunk order; an empty stream yields nothing; malformed frames raise `McpError(PROTOCOL_ERROR)`.


**Typed helpers vs `call_tool`.** The curated typed methods (remember/get/query/query_rows/discover_schema/prepare/agent …) cover the canonical Database API; every other tool is called through `call_tool` with `protocol/tools.json` (the versioned registry artifact generated from the live server).


**Retries and idempotency.** Only `retryable` errors may be retried (with backoff); the one automatic retry the SDK performs is the NOT_LEADER redirect re-dial. Generic `call_tool` calls have no idempotency key — the server keys only `remember`, `supersede`, `split_entity`, batch per-op and transaction ids — so an unkeyed write must not be retried blindly (SDK-08 boundary).

- Install from source: `pip install .` (maturin builds the Rust core; one abi3 wheel covers Python 3.9+)
- Tests (the fuzz estate included): `python -m pytest tests/`
- License: AGPL-3.0-only
