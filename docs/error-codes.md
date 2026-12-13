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
| -32601 | Method not found | `dispatcher.rs` unknown-method arm (cl01c) |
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

| Code | Wire code | Meaning | Produced by |
|------|-----------|---------|-------------|
| UNKNOWN_TOOL | -32602 | `tools/call` named a tool that does not exist or is not exposed to this session | `dispatcher.rs` tools/call (AIKOQL-011) |
| INVALID_ARGUMENT | -32602 | a tool argument the tool does not declare, or of the wrong JSON type or value; the message names the argument, never its value. Each `batch` operation is checked as the tool it calls, before any runs: one bad operation refuses the whole batch and names its index. REST: 400, for the JSON body of a POST route that calls a tool, checked after the session (no session is still 401); GET query strings are not checked | `tool_registry.rs` `validate_args`, `dispatcher.rs`, `native.rs`, `api_rest.rs` `REST_TOOLS` (AIKOQL-003) |
| ACCESS_DENIED | -32001 | a network session (TCP, HTTP `/mcp`, native) named a tenant other than its token's — in a tool's arguments, a `batch` operation, a `txn_stage` op, `resources/read`, `prompts/get` or a native PREPARE — or a token with no tenant named one. Refused before the arguments are checked, and audited (`denied:tenant`); the message repeats only the tenant the caller named. Naming the token's own tenant, or none, goes through; stdio is not refused. REST refuses a tenant the user may not use with 403 | `session.rs` `refuse_foreign_tenant`, `dispatcher.rs`, `native.rs` |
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
| VALIDATION_ERROR | no | "missing", "invalid", "bad" | get without a koid (cl01f) |
| RATE_LIMITED | yes | "rate", "too many" | rate-limit refusal |
| TIMEOUT | yes | "timeout", "timed out" | operation timeout |
| RETRYABLE | yes | "retryable" | kernel retryable error (e.g. similarity during enrichment catch-up) |
| INTERNAL | no | fallthrough | txn_commit of a never-opened txn (cl01f) |
| NOT_A_PROGRAM | no | "not a program" | program tool on a non-program KOID |
| COMPILE_ERROR | no | "compile", "parse", "syntax", "aikoql1" | aikoql parse errors, `AIKOQL1xxx` prefix (cl01f) |
| NOT_LEADER | yes | "not leader" (checked first) | a write to a node fenced by a newer replication term (MRFC-0080 R4d); carries `leader` — the newer leader's client address — when known (replication_failover.rs) |

RATE_LIMITED, TIMEOUT, VERSION_CONFLICT, RETRYABLE and NOT_A_PROGRAM have
no dedicated producer pin in cli_contract.rs: their producers need config- or
timing-dependent harnesses. The sv-suite and test_mcp_client.py exercise them
on the happy paths of their subsystems.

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
