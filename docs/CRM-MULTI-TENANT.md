# Using AIKOQL for many tenants (a CRM's agent memory)

For a CRM that serves many companies and gives each company's agents memory in AIKOQL. Status: **fit for a trial with test data**; shared multi-tenant service
is still not a supported mode (`SUPPORTED_DEPLOYMENT_MODES.md` section 6: a dedicated instance per customer is the only isolation model supported). This page says what
the code does for tenant isolation, how to configure it, what was tested and what was not. The assessment this follows is `ASSESSMENT-CRM-AGENT-MEMORY.md`.

## The token model

One token per agent (or per tenant), set on the server with `--tcp-token TOKEN:TENANT:ROLES` or a token file (`AIKOQL_TCP_TOKEN_FILE`, one spec per line).

| Token | Spec | Used by |
|---|---|---|
| A tenant's agent | `tok-acme:acme:agent` | the CRM, when it acts for company "acme"; the server stamps the tenant on every call from the token, never from the request |
| The operator | `ops-tok::admin` (no tenant) | the CRM's own back end, kept server-side, for backups, metrics, schemas, indexes and audit |

Rules that the isolation tests assume:

- A tenant token carries only agent roles (a name like `agent`), **never** `operator`, `admin` or `auditor`. A tenant-scoped `admin` still cannot reach the server-wide tools
  below, but it passes every other role check and can deploy programs, agents and views inside its tenant.
- The operator token is untenanted and never handed to a tenant or its agents.
- Run one server with its own `--memory-dir`; tenants' memory files go in `<memory dir>/tenants/t-<tenant>/` (a mirror: they are never re-imported at start, so the database is the source of truth).
- Do not expose the HTTP port (`--metrics-addr`) to tenants' networks without a reverse proxy: `/metrics` (Prometheus) and `/api/v1/metrics-info` answer without a login with store-wide counts (journal sequence, objects by lifecycle). `/health` reports only the node's role and readiness.
- Register schemas and indexes with the operator token. Give a unique constraint `scope: Tenant`, or a value that exists for one tenant is visible as a conflict to another.

## What the server enforces

- **Identity from the token.** A request's `tenant`, `subject` and `roles` arguments are replaced by the token's; `session_init` cannot set them; a tenant named inside a `batch` operation is ignored and
  the object lands in the caller's own tenant.
- **Objects.** Reads, writes, deletes and searches are filtered by tenant in the kernel; another tenant's koid answers `ACCESS_DENIED`.
- **Memory files.** A tenant's files live in their own directory; a network caller naming `memory_dir` is confined to it (naming the server's directory or another tenant's is refused).
- **Server-wide tools** refuse any tenant-scoped token whatever its roles: `backup`, `restore`, `list_backups`, `verify_backup`, `storage_stats`, `storage_compact`,
  `storage_checkpoint`, `constraint_diagnostics`, `metrics`, `audit_report`, `compliance_report`, `evidence_pack`, `register_schema`, `index_create`, `check_triggers`.
- **Triggers** run as the tenant that deployed them and fire only for that tenant's objects; only the operator's untenanted token can fire them.
- **`health`** keeps readiness, lag, uptime, the semantic state, the journal sequence and the audit hash for a tenant (`AS_OF JOURNAL` and knowledge revisions use them), without the store-wide object count.

## Tenant tokens on a running server

Put the tokens in a file and start the server with `AIKOQL_TCP_TOKEN_FILE=/path/tokens`: one `TOKEN:TENANT:ROLES` per line (`#` comments and blank lines are skipped). The server re-reads it every two seconds
(it also follows a Kubernetes Secret update). Add a line to admit a tenant's token; remove it and the token is refused and what it opened ends: MCP-over-HTTP requests and event streams, line-TCP and native
connections (also those that only listen), and a replication standby's stream. A file that is empty or has a malformed line is ignored and reported once; the log never contains the file's text. Tokens given
as `--tcp-token` flags are not reloaded. (Tests: `server_lifecycle.rs` sv010c/d, `tenant_probe.rs`, `replication_failover.rs`.)

## What was probed, by transport

`crates/services/api/mcp/tests/tenant_probe.rs` starts a real server with two tenants and an operator, stores data holding a phrase tenant globex never sends, and then, as globex
(a plain agent token, an operator-role token and a tenant-scoped admin), calls every tool in the registry (111) on each of acme's objects, in two argument forms, with the rate limit off. Nothing of acme's may come
back and acme's objects must be unchanged. It fails on the code before the fixes.

| Transport | Status |
|---|---|
| MCP over HTTP (`/mcp`, bearer token) | probed as above |
| Native TCP protocol | dispatches through the same function (`call_tool`), so it meets the same gates; not probed separately |
| stdio | one local user; no tenants |
| REST (`/api/v1/...`) | a tenant's agent token is refused on every authenticated route ("invalid session"); REST logins are server-level users with no tenant |
| Studio (web screens) | not probed; tenants have no user account, so no login |
| `batch` | its four operations probed (cannot reach another tenant's objects or carry its identity) |

## Memory and latency of one node

One workload, measured (`benchmarks/results/serving-node-profile-10x1000.txt`): a release build on a CPU (Apple silicon Mac mini), default tier (embedder, reranker and entity tagger), 10 tenants with 1,000 memories each
(10,000 in all). The server process held **446 MiB** with the models loaded and an empty store, **781 MiB** at the peak of the load, **744 MiB** steady a minute later and **892 MiB** after 600 searches and some writes. Stores took
about 55 ms each (the embedding is done in the store) and the embedder was caught up half a second after the last one. `memory_search` took a median of **571 ms** and a p95 of **814 ms** idle, and 523 ms and 667 ms while
another tenant wrote twice a second; the semantic leg ran on every search. A leader and a standby each need this memory. Not established: how memory and latency grow with the store (one size was measured), and any GPU or
strong-tier figure (`RETRIEVAL-TIERS.md` has per-call costs). `compile_context` is for an indexed code project, not for memories, and was not measured.

## What the probe found and fixed

A tenant could read another tenant's private memory by passing `memory_dir` set to the server's memory directory; two tenants' same-named memories shared one file on disk (a write replaced the
other's, a delete removed it); a tenant's `admin` token listed every tenant's object ids with `audit_report` and a tenant's `operator` token could `backup` and `restore` the whole store; and an
unprivileged tenant token could register schemas and indexes in the shared registries (its enforced check blocked another tenant's writes; its unique constraint answered whether a value exists elsewhere). Two agents of one tenant could read each other's private memories the same way (the raw file search ignores owners),
copy one through `memory_update`, and delete each other's mirror files. Triggers ran as an unscoped admin whoever deployed them, and any tenant could fire every tenant's triggers with `check_triggers`.

## Residuals

- Memory directories created by older versions have tenants' files at the top level. They stay where they are, are no longer written by tenants, and are imported at start as untenanted memories that
  tenants cannot read (probed).
- The unauthenticated `/metrics` and `/api/v1/metrics-info` return store-wide counts (see the token rules above).
- `health` shows a tenant the store-wide journal sequence and audit hash: opaque counters that reveal how much is being written overall, not what. They stay because `AS_OF JOURNAL` and knowledge revisions are built from them.
- A constraint with the default uniqueness scope is store-wide even when the operator registers it.
- Tenant-scoped admin tokens: avoid; they exist only because `admin` is a role like any other.
- **OAuth callers are untenanted** (`MCP-HTTP` with `[auth]` logins): an OAuth user with the `admin` role reaches the server-wide tools. Do not let tenants sign in that way.
- **Several agents in one tenant.** A memory is private to the agent that stored it. A network caller never uses the raw file search (it ignores owners), and its delete and update never touch a memory it does not own
  (probed with two agent tokens in one tenant). The mirror file for a given name is shared by the tenant's agents and is last-writer-wins on disk; the database is authoritative and is never affected.
- **Triggers:** a trigger program's result is discarded, so a firing cannot be observed through the API. The identity a trigger runs as and the events it may see are tested as rules (`knowledge_runtime.rs`), not by watching a
  firing end to end.
- On restart, legacy top-level memory files are imported as the operator's own (untenanted) memories; no tenant can read them (probed).
- Not probed: the native protocol on its own; OIDC and multi-user sign-in; behaviour under failover.

## The report's acceptance tests

| # | Test | Status |
|---|---|---|
| 1 | Cross-tenant probes through every interface find and change nothing | **Passed** for MCP over HTTP, `batch`, memory files and REST; native protocol shares the dispatch; Studio not probed |
| 2 | A tenant is added and removed on a running server | **Passed** for a token file over MCP-HTTP, line TCP and the native protocol, and for a replication standby (a revoked token's sessions end; see "Tenant tokens on a running server"). Not covered: `--tcp-token` flags, the standby's own token and OAuth grants, which need a restart or were not examined |
| 3 | Web screens and REST sessions cannot be reached by tenants | **Passed**: REST refuses tenant tokens; Studio's data routes (`/api/graph`, `/api/v1/…`) answer 401 to a tenant token sent as a bearer header or as the session cookie, for an agent, a developer and a tenant admin, and neither they nor the Studio page carry the tenant's data (`tenant_probe.rs` `studio_screens_and_their_data_routes_refuse_every_tenant_token`): the HTTP API takes only login sessions, which carry no tenant |
| 4 | Killing the leader promotes the standby with every acknowledged write, and clients reconnect | **Passed** on one machine (`replication_failover.rs` `killing_the_leader_keeps_every_acked_write_and_the_client_reconnects`): a synchronous HA pair over MCP-HTTP; 30 writes acked through the leader, the leader killed, the standby wins the lease; a client that knows both addresses reconnects to the promoted node and reads every acked write back, and once the old leader has rejoined as a standby it writes again (a synchronous leader takes writes only with a standby). Async mode loses 1-3 acked writes (AK-8 measurement). Not run: separate hosts, a network partition |
| 5 | `restore-drill` from S3 passes on a fresh machine | **Passed** (2026-12-03): a leader archived 20 records and an erased one to `s3://aikoql-s3-bucket/it-drill-…` (snapshots, log, the erasure ledger); a fresh EC2 instance (m7i-flex.large, Ubuntu 24.04, eu-north-1) with only a role reading that prefix built `a63b4c5` and ran `restore-drill --expect-min-seq 23`: restore to seq 26, the store opens, the ledger applied, healthy, 21 objects (the erased record absent), 279 ms. Everything torn down after |
| 6 | Context lookup stays inside the agent's time budget and memory inside its limit | **Measured for one workload** (below); the budget and the limit are yours to set, and a larger store is not measured |
| 7 | Agent answers are better with this memory than without it on a fixed test set | measured on public multi-hop and conversation sets (`HIPPORAG-COMPARISON.md`: F1 57.9 against 34.8 with no passages); **not run on CRM data** |
| 8 | Deleting a record or a tenant removes it from memory, and from the archive within a stated time | **Passed for a record** (AK-7, PR #58): a legal erase is unreachable at once; the purge removes its bytes from the server, standbys, the retained replication log, indexes, memory files, uploads, derived records and earlier notes; restores (pitr, restore-drill, local backups) erase it again from the erasure ledger. Stated time: live systems within 1 hour, all backups within 30 days with `--archive-retention-days 30` (formula in `AK7-PHYSICAL-ERASURE-DESIGN.md`). Tested in `replication_failover.rs`. For a whole tenant, destroy its instance and its archive |

(The three "see" rows are filled in as the matching work lands.)
