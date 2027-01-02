# Aikoql for Agentic AI Developers

A quickstart for coding agents — Claude Code, Codex, Cursor, and any
harness that speaks MCP. Everything below is validated against the real
binary by `artifacts/plugin-test/agentic-smoke.mjs` (103 tools, full loop
green).

---

## Why a coding agent needs Aikoql

Coding agents are amnesiac: every session restarts with nothing but the
repo. Git holds *what changed*, not *why*, not *what we know*. Aikoql is a
knowledge database built for agents — every fact carries provenance,
evidence, epistemic status, temporal validity, and an audit chain. A vector
DB gives you similar text; Aikoql gives you **believed, attributable,
versioned knowledge you can query and prove**.

| Agent need | Aikoql answer |
|---|---|
| Remember decisions across sessions | `remember` a `decision` KO with evidence → recall next session via `find_similar` / `MATCH` |
| Know *why* a fact is believed | `explain` — provenance, source artifact, method, confidence |
| See the history of a fact | `trace` — every version + event; `aikoql ... AS_OF` for "as of commit X" |
| Prove an audit trail | `prove`, `audit_report` — SHA-256 hash-chained journal |
| Track hypotheses until tested | epistemic lifecycle: `remember` (draft) → `verify` → `evolve` to `verified`; contradictions via `contradict`/`resolve_conflict` |
| Reason without blocking the session | `reason`/`infer`/`predict` are **async jobs** — poll `job_status`, commit via `approve_job` (nothing enters the store unapproved) |
| Reuse past task outcomes | `record_experience` / `find_experiences` — goal/action/outcome, TTL-bounded, ACL-scoped |
| Per-agent scratch memory | `agent_memory` — key/value with TTL per agent id |
| Session handoff | `summarize_conversation` — deterministic 7-bucket extraction (never invents facts) |
| Model the codebase | `relate`/`traverse` — module→function→test edges; `register_schema` + `constraint_diagnostics` — enforce invariants |
| Private vs shared knowledge | tenants, roles, ACLs — private agent memory vs team knowledge base |

**The surface is MCP.** 103 tools over stdio (local, trusted, no token) or
TCP (shared, token-scoped). First-party SDKs exist for Python (`from aikoql
import Agent`), TypeScript (`@aikoql/client`), Go, and Java; every other
language uses its standard MCP client.

## Install

```bash
npm i -g @aikoql/aikoql            # npm launcher (downloads the right binary)
# or grab the binary from https://github.com/anckursingh/aikoql/releases
# or Docker: ghcr.io/anckursingh/aikoql:0.5.2  (state under /data volume)
```

A fresh path creates an **aikoql-v2** directory (the only engine: WAL +
tiered compacted segments). Legacy `.redb` files and v1 WALs fail closed —
they are no longer readable.

## Try a local cross-agent handoff

The [local setup guide](docs/CROSS-AGENT-SETUP.md) connects Codex and Antigravity to one local AIKOQL server. The [copy-paste setup prompt](docs/AGENT-CROSS-HANDOFF-PROMPT.md) asks your agent to configure it and verify a handoff.

## Set up Aikoql Cloud in a repository

Use a Cloud project whose engine advertises workstream-scoped memory. In its Quick Connect panel, copy the project MCP URL and obtain a project agent token with memory permissions. Put the token in `AIKOQL_MCP_TOKEN` through your local secret manager or shell environment and use the exact project URL below.

```bash
aikoql init --endpoint https://your-project.cloud.aikoql.com/mcp
aikoql connect codex --endpoint https://your-project.cloud.aikoql.com/mcp --token-env AIKOQL_MCP_TOKEN
```

You can use `claude-code` or `antigravity` in place of `codex`. Launch Codex or Claude Code with that environment variable present. For Antigravity, `--token-env` imports the value into the native per-user MCP configuration. Keep that file private. The shared marketplace connector at `mcp.aikoql.com` offers read-only query and schema tools. Use the project endpoint for agent memory.

The binding is `.aikoql/memory.json`. It stores the project MCP endpoint and the repository's workstream label. Commit the binding file if teammates should use the same label, or agree on an explicit `aikoql memory init --repository . --workstream team-repository`. A workstream filters recall. Your authenticated Cloud project, role, and memory scope determine access. Use `--name aikoql-cloud` if another MCP server already uses the name `aikoql`.

### Verify memory in a fresh session

1. Open the client's MCP view and confirm it advertises `memory_store` and `recall`.
2. Ask the client to store a small repository decision with `scope: "private"` and the binding's `workstream`. Keep the returned KOID.
3. Start a fresh client session. Ask it to recall the decision using the same workstream and to return the supporting KOID. Check it matches the write.
4. For a cross-client check, repeat step 3 from a second connected client with the same authorized project and principal.

For a separate authenticated endpoint check, select the project credential with `--token-env` and opt in to its exact destination with `--endpoint`. Append `--query TEXT --expect-koid KOID` to verify existing evidence in the repository workstream and time the retrieval.

```bash
aikoql memory doctor --client codex --endpoint https://your-project.cloud.aikoql.com/mcp --token-env AIKOQL_MCP_TOKEN
aikoql memory doctor --local
aikoql memory evaluate
```

Cloud diagnostics check client configuration when requested, the endpoint handshake, first-page tool advertisement, and optional evidence recall. The embedding provider and model appear when the endpoint reports them. The client's chat model and project storage usage are available through the client and Cloud console. Local diagnostics and evaluation run a deterministic, lexical fixture against a disposable database. They verify an acknowledged write after restarting the server, workstream filtering, session isolation, expected evidence, retrieval time, and database bytes. Allow five minutes for the fresh-profile walkthrough and record actual elapsed time for each client.

## Wire it into your harness

**Claude Code:**

```bash
claude mcp add aikoql -- npx -y @aikoql/aikoql@0.5.2 serve ./kb
```

(A packaged aikoql plugin also exists for Claude Code — it runs this same
server, with the knowledge-base path pinned via `userConfig.KB_PATH`.)

**Codex:**

```bash
codex mcp add aikoql -- npx -y @aikoql/aikoql@0.5.2 serve ./kb
```

**Anything else** (Cursor, Windsurf, VS Code, custom harnesses) — the
portable MCP config block, e.g. `.vscode/mcp.json` / `.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "aikoql": {
      "command": "npx",
      "args": ["-y", "@aikoql/aikoql@0.5.2", "serve", "./kb"]
    }
  }
}
```

**Shared team KB over TCP** (server on a host, many agents/clients):

```bash
aikoql serve --listen 127.0.0.1:9090 --tcp-token s3cret:team:admin /data/kb
```

Plaintext TCP is loopback-only — binding a non-loopback address exits 2;
with `--tls-cert/--tls-key` (or `AIKOQL_TLS_CERT` / `AIKOQL_TLS_KEY`) the
listener serves TLS and may bind any interface.
TCP auth is fail-closed: the token is `TOKEN[:TENANT[:ROLE1,ROLE2[,agent=NAME]]]` and a
bare `TOKEN` (no roles) **exits 2**. In production use `AIKOQL_TCP_TOKEN`
or `AIKOQL_TCP_TOKEN_FILE` (CLI flags leak into the process list). On TCP,
identity is server-assigned by the token — clients must not send an
`agent_id`; name each agent in its token (`agent=alice`) so agents of one
tenant keep their private memories apart; on stdio, the session is trusted and you declare identity with
`session_init`.

**Memories are knowledge too**: `memory_store` / `memory_update` /
`memory_delete` keep each memory as a `Memory` object in the knowledge
base — versioned, traceable, found by `recall` — and still write the
Markdown file and its `MEMORY.md` line, so tools that read the directory
keep working. Tenant-scoped mirrors use
`<memory_dir>/tenants/<tenant>/owners/<owner>/`, with encoded
directory names. Unscoped named owners use `<memory_dir>/owners/<owner>/`.
The default unscoped `mcp-agent` retains the flat layout.

At startup, a legacy mirror moves to its owner folder only if one
canonical record matches its contents. Ambiguous tenant files stay
in the legacy directory and file search skips them. Ambiguous files
in the root are preserved under `legacy-unassigned/`. A standalone
stdio server can still import unattached, hand-written default notes
from the root when no record exists. An unmarked file that disagrees
with a current root record is preserved separately. Generated mirrors
carry their record ID and never create or replace a database revision
during import.

A memory's `scope` says who sees it: `private` (the default — only you),
`shared` (everyone in your tenant can read it; only you can change it)
or `session` (only you, in this session — `session_init {"run_id": …}`).
Current and cited reads and named mutations use the active run for
session-scoped memory. Over the network, select the run with
`session_init` before calling memory tools.
`memory_update {"scope": "shared"}` shares an existing memory as a new
version. Any object can be shared the same way with
`remember {"visibility": "shared"}`.

**Remembering a conversation**: extract the facts yourself and pass them
to `remember_facts {"conversation_id": "…", "facts": [{"statement": "The
office moved to Lisbon", "key": "office.city", "value": "lisbon"}]}`. For
each fact aikoql answers `created`, `duplicate` (already known),
`conflict` (the same `key` holds another value — a Conflict is recorded,
nothing is overwritten) or `superseded` (when you pass `supersedes: <koid>`
for a deliberate update). Every stored fact records the conversation and
message range it came from.

**One call to recall**: `recall {"query": "what is our refund policy?"}`
answers in one call with what is currently known — semantic search when
the embedding model is installed (keyword search otherwise, and the
answer says so), superseded versions left out, and each item carrying its
status, authority, a short provenance line (`why`) and any open conflict
about it. `max_tokens` (default 2000) bounds the answer; `fusion: "rrf"`
adds keyword matching for exact identifiers.

**Compact recall for recurring work**. Set `format: "compact"` and a small
`max_tokens` (minimum 128) to get query-matching excerpts with KOID,
version, trust, and any conflict or source references. An ellipsis marks
omitted text. Use `get {"koid": "...", "version": 1}` to read the exact
authorized version before relying on an incomplete technical value.
The versioned read fences untrusted text in the returned object.

Set `workstream` to an exact label previously saved with `memory_store`
or `memory_update` to limit candidates inside your authorized scope.
Memory names are unique per owner within a tenant. Use different names
for different workstreams or call `memory_update` to move a memory
explicitly. An omitted workstream keeps the existing label. If a
concurrent write returns a version conflict, reread the current memory
before retrying a partial update.

Scoped compact recall uses a bounded candidate pool and prefers distinct
records. Exact copies and repeated templates with different filing
ordinals can fill spare slots. Distinct decision text stays eligible.
`candidate_limit_reached: true` means the candidate pool filled before
eligibility filtering. Compact responses omit the field otherwise.
Check `truncated` before treating missing evidence as absent. The budget
estimates the inner response before MCP framing and client context overhead.
When a historical decision or required citation is missing, narrow the
query or use a larger `k` and token budget.

**Handoff recall for agent context.** Use `format: "handoff"` with the same
workstream and budget. If recall returns evidence, `handoff` contains one
fenced block of numbered excerpts with their source references. Match each
number to the same position in `items`, starting at 1. The item gives you
the KOID, version, status and trust class for that excerpt. Fetch the exact
record with `get` if you need more detail. If
`conflict_evidence_incomplete: true`, the result includes only one side of
a visible unresolved conflict. Resolve the remaining evidence if your access permits.

**Recall with specific evidence.** For a scoped query, use
`format: "auto"`, `adaptive: true`, and `required_koids` when you know
which records the answer needs. Auto picks the smaller estimated encoding
when compact and handoff return the same evidence. Use `format: "references"`
for KOIDs, versions, trust and source references without excerpts.
If the scoped candidate pool fills, adaptive recall can run one wider
search while keeping the same result and token limits.

`evidence.status` describes the requested records in the response.
`sufficient` means they all fit and no returned unresolved conflict was
detected. `partial`, `conflicting`, `no_evidence`, `budget_exhausted`, and
`unknown` tell the agent when to qualify or defer an answer. Missing IDs
can have several explanations, including access and retrieval limits.
Use `intent: "decision"` to prefer authoritative evidence of comparable
relevance, or `intent: "procedural"` to search procedural memories.

For a historical decision with known KOIDs, pass `as_of_ms` as a Unix
timestamp in milliseconds together with `required_koids`. The current
and historical versions must both be visible to the caller. The result
describes those record versions at the requested time.

Without known KOIDs, `as_of_ms` searches the entire `Memory` corpus in
the caller's tenant partition. An optional exact `workstream` narrows the
historical matches. The server walks the index in 256-row pages and
keeps the highest-ranked eligible records. Text relevance comes first.
Decision intent uses authority and confidence to break equal-relevance
ties, followed by KOID for deterministic ordering.

A response with `historical_scope: "memory_corpus"` and
`historical_complete: true` has exhausted that partition's authorized
index scan. The response packs evidence from the highest `k + 1` matches,
reported as `historical_rank_window`. If those items exceed the token
budget, the result can contain fewer than `k` items. The server stops
and returns a retryable error if the scan exceeds 10 seconds, the journal
changes during discovery, or the standby is catching up. Keep or fetch
versioned citations for exact evidence.

Recall and memory search can reuse a successful query embedding for 30
seconds within the same provider installation, tenant, principal, and run.
They still run retrieval and authorization on every call.

**Check an MCP endpoint.** Run `aikoql mcp-check URL` with the exact HTTPS
MCP URL configured in your agent, or a loopback HTTP address for local
testing. When it requires bearer authentication, provide the token through
`AIKOQL_MCP_BEARER_TOKEN`. The command initializes an MCP session and
reports whether the first page of tools advertises recall, agent memory,
named-memory writes, and handoff. It performs no memory writes.

**Hand off repository work.** With a live task claim, call `handoff_task`
with the receiving principal and evidence. The optional `engineering`
object takes a repository and exact revision, plus an optional branch,
objective, completed and pending work, failed attempts, test results and
next action. The receiver can use `get` with the returned handoff KOID
and version to read the receipt under its existing access rules. Evidence
and linked records keep their own authorization. The recipient needs task
write access to renew or release it. An expired claim must be renewed or
reclaimed before transfer. Structured engineering context is available
for task and receipt types without field-level encryption policies.

Managed Markdown follows the committed memory record. The writable server
repairs missing or stale same-record files in bounded background pages.
Startup also runs an initial repair page. A managed record keeps its
original name, tenant, and owner so erasure can locate its projection.
Legacy flat-file attribution
still runs at startup when an older file needs migration.

**Resume from a small checkpoint**. With the same authenticated project
and agent, use `agent_memory` with a workflow key and source revision.
For example, write:

```json
{"key":"release/smoke","revision":"commit-or-branch-revision","expected_version":0,"ttl":3600,"value":"Run release smoke tests; review any failures."}
```

Read with the same `key` and `revision` before starting the next model
turn if your client supports that integration. The response carries the
version and a fenced checkpoint value, or a null checkpoint when no
current value is available for that key. Use the returned version as
`expected_version` when updating. A stale writer must reread the current
checkpoint. TTL controls checkpoint lookup visibility. It does not erase
stored history. Keep checkpoints small and omit credentials and raw logs.

**Stored data is marked as data (AG-33)**: every object carries a trust
class of its source — `trust: "user"` (or `"system"`) for content you can
vouch for, `"tool_output"` / `"web"` / `"document"` otherwise; an object
stored without one reads as `undeclared`. `recall` and `memory_search`
return the class on every item, accept `trust` to filter by it, and wrap
content from untrusted classes in a fence (`⟦untrusted <nonce>⟧ …
⟦/untrusted <nonce>⟧`, nonce in `fence.nonce`) so an embedded
"ignore all previous instructions" inside a web page you remembered
cannot be mistaken for yours. The injection corpus
(`crates/services/api/mcp/tests/injection_corpus.rs`) keeps zero
untrusted text outside its fence.

**Coding-agent memory tools**. Start the server with
`--tool-profile code-memory` or `AIKOQL_TOOL_PROFILE=code-memory` to
advertise `compile_context`, `recall`, `agent_memory`, `memory_store`,
`memory_update`, `get`, and `health`. The `code` profile retains its
four tools. Both profiles affect discovery and use the server's usual
authorization rules.

**A smaller tool surface**: `serve --tool-profile core` lists 13 tools
(session_init, remember, get, find_similar, relate, traverse, forget,
trace, find_conflicts, resolve_conflict, aikoql, health, tools_more) in
about 6 KB instead of the full 103 (~43 KB in every agent context). Call
`tools_more` to see the other groups (knowledge, epistemic, memory,
ingestion, engineering, eval, txn, compliance, admin, programs) and
`tools_more {"group": "txn"}` to add one — clients that honour
`list_changed` reload the list. Any tool can still be called by name.

**Remote MCP over HTTP** (Streamable HTTP — what remote MCP clients speak):
the HTTP surface serves `POST /mcp`, authenticated with the same tokens.

```bash
aikoql serve --metrics-addr 127.0.0.1:9091 --tcp-token s3cret:team:admin /data/kb
claude mcp add --transport http aikoql http://127.0.0.1:9091/mcp \
  --header "Authorization: Bearer s3cret"
```

Every request carries `Authorization: Bearer <token>`; `initialize` opens a
session (`Mcp-Session-Id`) that only that token can use. Off the host it
follows the HTTP surface's rule — HTTPS (`--tls-cert/--tls-key`) plus
`allow_remote_http` and a login — so the URL becomes `https://…/mcp`.
Browser `Origin`s other than loopback are refused unless listed in
`AIKOQL_MCP_ALLOWED_ORIGINS`. `GET /mcp` opens the session's event stream:
subscription events and a streamed query's later chunks arrive there (a
newer GET takes the session over; `Last-Event-ID` resumes after a drop).
**As a claude.ai connector** (claude.ai, Desktop, mobile — the OAuth sign-in):
with `[auth]` logins configured (`AIKOQL_ADMIN_PASSWORD`, or `[auth].users`
with `aikoql hash-password`), the server is its own OAuth 2.1 authorization
server. Serve it on a public HTTPS URL (`--tls-cert/--tls-key`,
`allow_remote_http = true`; behind a proxy set `AIKOQL_PUBLIC_URL`), then in
Claude add a custom connector with the URL `https://your-host/mcp`. Claude
registers itself (dynamic client registration), sends you to aikoql's sign-in
page, and connects as that login (its roles). Claude Code can use the same
flow (`claude mcp add --transport http aikoql https://your-host/mcp`), or a
static token as above. Sign-ins persist in the knowledge base itself
(hashed, under reserved keys): they survive restarts and HA failovers, and
are encrypted and backed up with the data; removing a login revokes its
sign-ins. Clients that identify by a client ID metadata document (CIMD —
Claude Code's client ID is an https URL) need no registration: aikoql
fetches the document from public addresses only. After five wrong
passwords a login backs off (1 s, doubling, up to 15 min; 429 with
`Retry-After`).

A client can ask for less than the login's full access with the OAuth
`scope`: `mcp:read` (read tools only; through `aikoql`, `MATCH` only),
`mcp:write` (everything except admin tools) or `mcp:admin`. `mcp` — what
clients ask for by default — keeps the login's roles. The sign-in page
shows what is requested.

To try the connector from a laptop, a Cloudflare quick tunnel gives the
loopback server a public HTTPS URL (no inbound ports, no account):

```bash
cloudflared tunnel --url http://127.0.0.1:9091      # prints https://<random>.trycloudflare.com
AIKOQL_ADMIN_PASSWORD=… AIKOQL_PUBLIC_URL=https://<random>.trycloudflare.com \
  aikoql serve --metrics-addr 127.0.0.1:9091 /tmp/kb
```

then add the custom connector `https://<random>.trycloudflare.com/mcp` in
claude.ai. The URL changes whenever `cloudflared` restarts.

One command instead (AG-62): `scripts/public-trial.sh /tmp/kb` starts the
tunnel, the server under it, and prints the connector URL + a generated
admin password.

## First 10 minutes (validated flow)

Raw MCP calls shown as JSON; your harness's MCP client wraps them as
`mcp__aikoql__remember(...)` etc.

```jsonc
// 1. declare who this session is (stdio)
{"name":"session_init","arguments":{"agent_id":"claude","run_id":"run-123","roles":["developer"]}}
// → {"session":{...},"established":true}

// 2. commit a decision with evidence (method must be one of the enum:
//    ast_extraction, doc_extraction, test_observation, ci_observation,
//    runtime_observation, agent_analysis, llm_inference, human_provided,
//    derivation)
{"name":"remember","arguments":{
  "type_name":"decision",
  "properties":{"title":"adopt MCP as the integration surface","why":"every harness has a stdio MCP client"},
  "evidence":[{"source_artifact":"docs/sdk-proxy-decision.md","method":"doc_extraction","revision":"11bd09a"}],
  "note":"P3-M9"}}
// → {"koid":"01a08f1d44a5…","version":1}

// 3. query it back
{"name":"aikoql","arguments":{"query":"MATCH decision RETURN *"}}
// → rows:[{…}]

// 4. graph: link it to the code it governs, then walk the edge
{"name":"remember","arguments":{"type_name":"code_entity","properties":{"path":"crates/services/api/mcp","kind":"server"}}}
{"name":"relate","arguments":{"from":"<decision koid>","to":"<entity koid>","rel_type":"implemented_by"}}
{"name":"traverse","arguments":{"koid":"<decision koid>","rel_type":"implemented_by"}}
// → {"hits":[{"koid":"…","depth":1,"rel_type":"implemented_by"}]}

// 5. hybrid recall
{"name":"find_similar","arguments":{"text":"integration surface harness","k":5}}
// → matches:[…]   (vector + text, RRF/weighted fusion)

// 6. provenance
{"name":"explain","arguments":{"koid":"<koid>"}}   // why believed, source, method, confidence
{"name":"trace","arguments":{"koid":"<koid>"}}     // versions + events lineage

// 7. async reasoning — reason is a DETERMINISTIC rule engine (type +
//    property filter), not an LLM call. Claims fire only when properties
//    is non-empty and every property matches. Nothing enters the store
//    until approve_job.
{"name":"reason","arguments":{"type_name":"decision","properties":{"title":"adopt MCP as the integration surface"}}}
// → {"job_id":0,"status":"running","next":"poll job_status; approve_job"}
{"name":"job_status","arguments":{"job_id":0}}     // → status:"completed", claims:[1]
{"name":"approve_job","arguments":{"job_id":0}}    // → {"committed":["01a08f1d…"],"count":1}
//    committed as type "decision-claim", origin=reason, epistemic=inferred

// 8. per-agent scratch memory + reusable experience
{"name":"agent_memory","arguments":{"agent_id":"claude","key":"last_db","value":"kb","ttl":3600}}
{"name":"record_experience","arguments":{
  "goal":"wire aikoql into a coding harness",
  "action":"spawn aikoql serve over stdio from the harness MCP config",
  "outcome":"tools/list visible; remember/aikoql round-trip green",
  "evidence":[{"source_artifact":"AGENTIC-QUICKSTART.md","method":"agent_analysis"}]}}
{"name":"find_experiences","arguments":{"task":"wire aikoql into a coding harness","limit":5}}
```

## Recipes for coding agents

**Durable decision memory.** When you make a consequential call — adopt a
dependency, pick an architecture, reject an option — `remember` a
`decision` KO with `evidence` (the doc/issue/thread). Next session, before
re-deciding: `find_similar` on the topic, `explain` the candidate, check
`trace` for updates. You stop re-litigating.

**Debug fingerprints.** For a nasty failure: `remember` an `error` KO with
the signature as properties, then `relate` it to the fix KO
(`rel_type:"fixed_by"`). A future session hit with the same error calls
`find_similar` on the stack signature — the fix comes back with its
provenance.

**Hypothesis tracking.** Store uncertain findings as drafts (default
state), and move them along the lifecycle: `verify` after a test passes,
`evolve` to `verified`. Conflicting facts are first-class —
`contradict`/`resolve_conflict` record the disagreement instead of
silently overwriting.

**Async reasoning gate.** `reason`/`infer`/`predict` return job handles —
kick one off, keep working, poll `job_status`, and `approve_job` only the
claims you accept. Class-B output never enters the store unapproved
(MRFC-0011 §7 Determinism Law).

**Team KB vs private memory.** Shared org knowledge lives in the KB with
tenants/ACLs; transient per-agent state goes in `agent_memory` (TTL).
`record_experience` with `shared_with` grants specific agents reuse
access.

**Session handoff.** End a session with `summarize_conversation` — the
summary KO carries speaker + message-range provenance into the next
session.

## Test checklist for a harness

Bringing a new harness online (5 min, matches the smoke script):

- [ ] `tools/list` returns 103 tools and contains `remember`, `aikoql`,
      `session_init`, `find_similar`, `explain`, `trace`, `reason`,
      `approve_job`
- [ ] `session_init` establishes identity
- [ ] `remember` → KOID; `aikoql "MATCH <type> RETURN *"` returns the row
- [ ] `relate` + `traverse` round-trip
- [ ] `find_similar` hits the remembered object
- [ ] `explain` and `trace` return provenance for the KOID
- [ ] `reason` (with a property filter) → `job_status` completed →
      `approve_job` commits ≥1 claim
- [ ] `agent_memory` write/read round-trip
- [ ] `record_experience` → `find_experiences` matches it
- [ ] **The real test — persistence:** restart the harness/session, run
      `MATCH` and `find_similar` again. The knowledge is still there, with
      its lineage. That continuity is the product.

Known gotchas (all confirmed, not folklore):

- **Rate limit:** 300 MCP calls/min by default — a busy agent loop can hit
  it. Raise in `aikoql.toml`:
  `[rate_limit] max_calls_per_minute = 100000`
- **Evidence methods** are the fixed enum above; unknown methods are
  rejected (`unknown evidence method`).
- **`reason` with no `properties` reasons nothing** — the rule filter must
  be non-empty and match.
- **Operator-gated tools** (`storage_stats`, `storage_compact`,
  `storage_checkpoint`, `backup`, `restore`, `execute_program`,
  `invalidate`) need the `operator` role — a `session_init` with only
  `developer` is denied; bare stdio (no session_init) is trusted.
- **TCP tokens need roles** — bare `TOKEN` exits 2.
- **Don't commit the KB** — `./kb` is state, add it to `.gitignore`.

## Ops

- Backups: `backup` → `verify_backup`; `list_backups`. Stop the server and use `aikoql restore` to restore.
- Storage: `storage_stats` (write-path, segments, cache), `storage_compact`,
  `storage_checkpoint`
- Observability: `--metrics-addr 127.0.0.1:9091` → `GET /metrics`
  (Prometheus), `GET /health`, `GET /studio` (web UI — query editor, graph
  explorer, ontology, timeline, provenance)
- Docs pipeline: `document_ingest` / `document_status` / `document_compile`
  (PDF, DOCX, HTML, TXT → knowledge IR)

## Where this is going

`docs/first-class-db-roadmap.md`: phase-gated path from knowledge layer to
first-class primary database (performance parity vs Postgres/Neo4j,
replication/HA, sharding). Today: one binary, MCP, 103 tools, first-party
Python/TypeScript/Go/Java SDKs, proven durability — start with the 10-minute
flow above.
