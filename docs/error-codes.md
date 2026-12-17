# Error Code Contract

Contract version: 1

The machine-readable error surface of `aikoql`. Every error an agent can
receive is one of the codes below — numbered wire codes on the JSON-RPC
frame, MRFC-0040 envelope codes inside tool results, kernel display tags as
message-text prefixes, and one SDK-side code raised client-side.

This file is the contract: it is pinned in both directions by
`crates/services/api/mcp/tests/cli_contract.rs` (cl01a needle pin, cl01b
source→doc completeness — a new code literal in the protocol source that is
not documented here turns that test RED).

## Wire codes

JSON-RPC 2.0 `error.code` on TCP/stdio frames. All server-produced.

| Code | Meaning | Produced by |
|------|---------|-------------|
| -32700 | Parse error: the frame is not valid JSON-RPC | `transport.rs` frame reader |
| -32601 | Method not found | `dispatcher.rs` unknown-method arm (cl01c): the message is "method not found", never the method sent; the refusal is audited once (`denied:unknown-method`); a request with an id to an unhandled `notifications/` method is one too (a notification gets no reply) |
| -32602 | Invalid params: missing/unknown arguments, malformed koid, parser guard | `dispatcher.rs` tool/txn arms, `tools/txn.rs` |
| -32603 | Internal error: tool failure or subscription ack of an unknown id — the message carries the kernel tag | `dispatcher.rs` `notifications/ack` of a never-subscribed id (cl01d) |
| -32000 | Connection cap exceeded or 1 MiB frame cap overflow | `transport.rs` P5-M11 guards |
| -32001 | Untrusted TCP session: no roles assigned, invalid or missing token | `authz.rs`, `transport.rs` initialize guard |
| -32002 | Request timeout: the request worker exceeded `request_timeout_ms` | `transport.rs` worker (P5-M11) |
| -32004 | Role→tool enforcement denied (PRR-2) | `tool_registry.rs` — defense in depth, no reachable producer: `serve` refuses a role-less `--tcp-token` at startup with exit 2 before any request can be routed (cl01e) |

## Application codes (`data.code`)

A JSON-RPC error that has a stable meaning carries it as a string in
`error.data.code`, beside the protocol number in `error.code`. SDKs report
`data.code` as the error's code and keep the number separately (Go:
`McpError.RPCCode`). The native protocol sends the same application code as
its error frame's `code` (a dispatch refusal with no name keeps the number).

The wire rule, the same in all five SDKs (pinned by the shared corpus surfaces
`rpc_codes` and `rpc_error`): `error.code` is the protocol number only when it
is a JSON integer — no fraction, no exponent, not a string — within
±(2^53-1), the range every SDK reads exactly (JavaScript's `JSON.parse` would
round a larger one); `-32602.0`, `1e3`, `"-32602"`, `true`, `null` and
`9007199254740993`, `-9223372036854775808` and an integer of any length past that (400 or 5000 digits) are no number, and such a frame is still the answer to its request, never noise. The same holds for a success reply holding a number f64 cannot hold (`1e400`, or a long digit run with an exponent): the frame is the answer to its id (Rust fails the call at once, `INTERNAL`, since it cannot read the value exactly), and a tool payload holding one is malformed in every SDK, never a rounded or infinite value (corpus `corp-b01`–`corp-b10`). `data.code` is an application code only when `data` is an object and
its `code` is a non-empty string; any other `data` is ignored. The error's code
is the application code, else the protocol number in decimal, else `INTERNAL`,
and is a string in every SDK; the protocol number is kept separately (0 when
there is none). The server only ever writes an integer `code` and a string
`data.code`. (TypeScript holds the number as a JS number, exact up to 2^53.)
An error member that is not an object is `INTERNAL` with no protocol number; an
error member that is `null` is no error. A response that matches its request is
never discarded because its error member is malformed: the SDK raises it, so a
call cannot wait out its deadline on a malformed error.

A `tools/call` result is read the same way by all five SDKs (corpus surface
`tool_envelope`). The result must be an object. Its text is the first element
of `content` that is an object with a string `text` member: image, audio,
resource and other blocks before it are skipped, later blocks are ignored, and
there is no text when no element qualifies. `structuredContent` is not read:
the server sends it beside the text block for the core tools that list an
`outputSchema` (the same data), and always writes the text block, so the text
is the one payload every tool has. `isError: true` is a failure;
`false`, absent or `null` is a success; any other `isError` — `0`, `1`,
`"false"` included — is malformed (an error, never data). A success is the text parsed as JSON (malformed when it is
not JSON). A failure is a typed error when its text is the envelope
`{"ok": false, "error": {...}}`, each field read on its own: `code` only as a
non-empty string (else `INTERNAL`), `message` and `suggestion` only as strings,
`retryable` only as `true`, `leader` only as a non-empty string; any other text
is `INTERNAL`. Either way the error's raw text (Go `McpError.Raw`, Python and
TypeScript `raw`, Java `getRaw()`, Rust `raw`) is that text exactly as the
server sent it, whitespace and escapes included, and empty when there was no
text. An error that is not a tool failure has no raw text (Go and Java `""`,
Python `None`, TypeScript `undefined`, Rust `None`).

| Code | Wire code | Meaning | Produced by |
|------|-----------|---------|-------------|
| UNKNOWN_TOOL | -32602 | `tools/call` (or a native EXECUTE) named a tool that does not exist or is not exposed to this session. The message never repeats the name (it is the caller's text): "unknown tool; tools/list names the tools this server offers"; the audit line records it as `<invalid>` unless it is plain | `dispatcher.rs` tools/call (AIKOQL-011) |
| INVALID_ARGUMENT | -32602 | a tool argument the tool does not declare, or of the wrong JSON type or value. The message never repeats caller text: an undeclared argument is not named (the message lists the arguments the tool does take), a declared one is named, and no value is ever repeated. Each `batch` operation is checked as the tool it calls, before any runs: one bad operation refuses the whole batch and names its index. REST: 400, for the JSON body of a POST route that calls a tool, checked after the session (no session is still 401); GET query strings are not checked | `tool_registry.rs` `validate_args`, `dispatcher.rs`, `native.rs`, `api_rest.rs` `REST_TOOLS` (AIKOQL-003) |
| ACCESS_DENIED | -32001 | a network session (TCP, HTTP `/mcp`, native) named a tenant other than its token's — in a tool's arguments, a `batch` operation, a `txn_stage` op, `resources/read`, `prompts/get`, `koql/query`, `koql/execute`, `aikoql/stream`, `koql/subscribe`, `koql/unsubscribe`, `resources/subscribe`, `resources/unsubscribe`, `notifications/subscribe`, `notifications/unsubscribe`, `notifications/ack`, or a native EXECUTE, PREPARE, QUERY, BEGIN, COMMIT or ROLLBACK — or a token with no tenant named one. A `tenant` that is `null` names none; `""`, a non-string or any other tenant is refused. Refused before the arguments are checked and before anything runs (a `batch` with one such operation runs none), and every refusal is audited exactly once (`denied:tenant`); the reply is a generic ACCESS_DENIED that names no tenant; the audit line records the tenant the caller named when it is plain (1 to 64 chars of `[A-Za-z0-9_:./-]`), else `<not plain>`. Naming the token's own tenant, or none, goes through; stdio is not refused. A TCP `session/init` naming any tenant (or roles, or an agent) is refused -32602 `INVALID_ARGUMENT` instead, audited once (`denied:tenant`, or `denied:identity` for roles or an agent). REST refuses a tenant the user may not use with 403 (`POST /api/v1/...` and the legacy `GET /api/...` routes alike), audited once (`denied:tenant`, label `rest`) | `session.rs` `refuse_foreign_tenant`, `dispatcher.rs`, `native.rs`, `api_rest.rs` `tenant_gate` |
| UNKNOWN_ONTOLOGY_CONCEPT | -32602 | a query named a type or class the caller cannot see: none exists, or none it may read (the two read alike). Built-in `aikoql:` types are always known. REST: 404 on `POST /api/v1/aikoql` and `GET /api/aikoql`. SDK-012 code since protocol `errors.json` 15 codes | `error_codes.rs`, `semantic_query.rs` `check_known` (AIKOQL-004) |

## Query warnings

Returned in a query answer's `warnings` list (`{code, message}`); the
answer still succeeds.

| Code | Meaning | Produced by |
|------|---------|-------------|
| AIKOQL1050 | a class was named through one of its terms | `compiler/src/resolve.rs` |
| AIKOQL1051 | source columns were kept apart because a canonical name took theirs | `semantic_query.rs` |
| AIKOQL1052 | a class was named through a deprecated term, such as the old name of a renamed class | `compiler/src/resolve.rs` |
| AIKOQL1053 | the query named a metric or dimension: MATCH reads classes; `metric_query` computes a metric | `semantic_query.rs` |
| AIKOQL1054 | `mode: semantic` was asked for, but no ontology class covers the query, so it ran as written | `semantic_query.rs` (AIKOQL-003) |

## Metric query codes

The `code` of a `metric_query` or `metric_answerable` answer that is not `answered`. These are
results, not errors: the call succeeds and `outcome` says what happened.

| Code | Outcome | Meaning |
|------|---------|---------|
| unanswerable | refused | the question cannot be answered; `categories` lists every reason |
| evidence_insufficient | refused | answering needs more than a limit allows (rows, groups, memory, time) |
| unsupported | unsupported | the metric's shape is not run yet |
| invalid_question | failed | a filter value does not fit its dimension, the window is inverted, a dimension repeats, the question lists more than 32 dimensions or 64 filters, or the tenant is not the caller's |
| semi_additive_tie | failed | two rows of one entity share the latest time of a period |
| semi_additive_entity_missing | failed | a row of a semi-additive metric has no entity |
| fan_out | failed | a row holds several edges of a join: it would be counted twice |
| scan_limit | failed | the question would examine more stored objects than the server's `[metric_query] max_index_entries` allows; the cap counts only the question's tenant's index entries; the answer names no count, and a question cannot lower it |
| stored_value_invalid | failed | a stored value does not fit its declared type |
| overflow | failed | a result does not fit its type |
| unknown_time_zone | failed | the metric's zone is not in the zone database |
| currency_code_missing | failed | an amount has no currency code |
| currency_code_invalid | failed | a currency code is not three upper-case letters |
| rate_missing | failed | no rate converts the pair (on that date) |
| rate_ambiguous | failed | more than one rate converts the pair (on that date) |
| rate_unusable | failed | a rate row cannot be used |
| internal | failed | the query could not be run |

Answerability categories: concept_absent, unmapped, metric_undefined, relationship_missing,
source_inaccessible, time_range_unsupported, ambiguous, evidence_insufficient.

## Envelope codes

MRFC-0040 structured errors: the `error.code` string inside a tool result
(`wrap_result`), classified from the message text by
`ErrorCode::classify`. Retryable codes carry `retryable: true`. Every
envelope error carries `hint` (what went wrong) and `next` (what to do)
beside `code`/`message`/`retryable` (AG-05); `suggestion` stays for older
clients and duplicates `next`.

| Code | Retryable | Classifier keywords | Produced by |
|------|-----------|---------------------|-------------|
| ACCESS_DENIED | no | "access denied", "unauthorized", "login required" | ACL refusal (sv-suite) |
| VERSION_CONFLICT | yes | "version conflict", "conflict" | OCC write at a stale version (sv-suite) |
| NOT_FOUND | no | "not_found", "not found", "notfound" | get of an unknown KOID (cl01f) |
| VALIDATION_ERROR | no | "missing", "invalid", "bad" | get without a koid; `filter_secrets` on a KO that is not a document or direct knowledge object |
| RATE_LIMITED | yes | "rate limit" or "too many requests" | actual rate-limit refusal; words such as "separate" in a parser hint do not make a compile error retryable |
| TIMEOUT | yes | "timeout", "timed out" | operation timeout |
| RETRYABLE | yes | "retryable" | kernel retryable error (e.g. similarity during enrichment catch-up) |
| INTERNAL | no | fallthrough | txn_commit of a never-opened txn (cl01f) |
| NOT_A_PROGRAM | no | "not a program" | program tool on a non-program KOID |
| COMPILE_ERROR | no | "compile", "parse", "syntax", "aikoql1" | aikoql parse errors, `AIKOQL1xxx` prefix (cl01f); REST `/api/v1/aikoql` returns 400 for these diagnostics |
| FAILED_PRECONDITION | no | the prefix `FAILED_PRECONDITION` (checked first, like UNKNOWN_ONTOLOGY_CONCEPT) | the request is well formed but the current state refuses it: removing a source an ontology still maps, registering a changed descriptor under an existing name, or changing a source in the server's file (AIKOQL-001, `sources/registry.rs`); REST `409` |
| NOT_LEADER | yes | "not leader" (checked first) | a write to a node fenced by a newer replication term (MRFC-0080 R4d); carries `leader` — the newer leader's client address — when known (replication_failover.rs) |

RATE_LIMITED, TIMEOUT, VERSION_CONFLICT, RETRYABLE and NOT_A_PROGRAM have
no dedicated producer pin in cli_contract.rs: their producers need config- or
timing-dependent harnesses. The sv-suite and test_mcp_client.py exercise them
on the happy paths of their subsystems.

## Audit lines

Every tool call, and each refusal listed below, appends one JSON line to
`<database path>.audit.log` (`audit.rs` `audit_log`): `ts`, `agent_id`, `tool`, `outcome`,
`detail`. Other refusals of a JSON-RPC method's own arguments (for example a `session/init`
with an empty tenant) are answered but not audited.

The `tool` label says what was called:

| Label | When |
|-------|------|
| the tool name | `tools/call`, a native EXECUTE, REST routes that call a tool |
| the method name | a JSON-RPC method refused or checked itself: `session/init`, `resources/read`, `prompts/get`, `koql/query`, `koql/execute`, `aikoql/stream`, `koql/subscribe`, `koql/unsubscribe`, `resources/subscribe`, `resources/unsubscribe`, `notifications/subscribe`, `notifications/unsubscribe`, `notifications/ack`, and any unknown method |
| `native:PREPARE`, `native:QUERY` | a native PREPARE or QUERY frame |
| `txn_begin`, `txn_commit`, `txn_rollback` | a native BEGIN, COMMIT or ROLLBACK frame (named as the tools they run) |
| `rest` | a REST request refused by the tenant gate (403) |
| `chat`, `sources` | the chat and source-schema routes |
| `<invalid>` | a label that is not plain (1 to 64 chars of `[A-Za-z0-9_:./-]`): a `tools/call` name or an unknown method is the caller's text, so it is never written back as sent |

Outcomes: `ok`, `error`, and `denied:<reason>`: `tenant` (a foreign tenant, see ACCESS_DENIED),
`identity` (a TCP `session/init` setting roles or an agent), `run_id` (a `session/init` with
`run_id: ""`, refused -32602 `INVALID_ARGUMENT` on every transport), `rate`, `capability`,
`tenant-scope`, `scope`, `no-roles`, `unknown-tool`, `unknown-method` (a JSON-RPC method the server does not have). A tenant in a `detail` follows the same rule
as the label: shown when plain, else `<not plain>`.

## Kernel error tags

`KError` display prefixes. These are message text, not codes — they ride the
message of a wire or envelope error and are classified by the envelope table
above (e.g. `NOT_FOUND: <koid>` → NOT_FOUND via the "not_found" keyword).

| Tag | Meaning |
|-----|---------|
| INVALID_OBJECT | malformed KOID or object payload |
| INVALID_SCHEMA | schema constraint violation |
| INVALID_QUERY | aikoql parse or semantic error |
| VERSION_CONFLICT | OCC expected/found version mismatch |
| CLAIM_CONFLICT | task claim/handoff refused — held by another agent or already released (AG-41) |
| ACCESS_DENIED | owner-default ACL refusal, or a query or write naming a property a policy hides from the caller (the names, never a value; see PROPERTY-POLICIES.md) |
| INVALID_STATE | illegal state transition |
| INVALID_EPISTEMIC | illegal epistemic transition |
| NOT_FOUND | unknown KOID or index entry |
| UNSUPPORTED_OPERATION | operation outside the current capability set |
| CANCELLED | streaming plan cancelled mid-scan (P5-M4) |
| INDEX_LAG_EXCEEDED | index behind the journal |
| JOB_REJECTED | async job refused |
| IDEMPOTENCY_CONFLICT | idempotency-key reuse across op kinds in one scope (T-70) |
| STORE | storage engine error |
| CODEC | serialization error |
| RETRYABLE | similarity arm: query embedded but no in-scope KO carries an embedding yet |
| CLAIM_CONFLICT | AG-41: a task claim lost — the KO is held by another agent until `until` |

## SDK-side codes

Raised by the Python SDK client-side; never sent by the server.

| Code | Meaning | Produced by |
|------|---------|-------------|
| VERSION_MISMATCH | `initialize` failed fast: `serverInfo.version` older than `MIN_SERVER_VERSION` | `python/aikoql/mcp_client.py` (test_version_contract.py test_sdk_rejects_old_server) |
