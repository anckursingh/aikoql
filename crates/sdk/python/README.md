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


**Typed helpers vs `call_tool`.** The curated typed methods (remember/get/query/query_rows/discover_schema/prepare …) cover the canonical Database API; every other tool is called through `call_tool` with `protocol/tools.json` (the versioned registry artifact generated from the live server).


**Retries and idempotency.** Only `retryable` errors may be retried (with backoff); the one automatic retry the SDK performs is the NOT_LEADER redirect re-dial. Generic `call_tool` calls have no idempotency key — the server keys only `remember`, `supersede`, `split_entity`, batch per-op and transaction ids — so an unkeyed write must not be retried blindly (SDK-08 boundary).

- Install from source: `pip install .` (maturin builds the Rust core; one abi3 wheel covers Python 3.9+)
- Tests (the fuzz estate included): `python -m pytest tests/`
- License: AGPL-3.0-only
# Experience memory

The optional `aikoql.experience` module builds a searchable projection of an
authorized agent's observations, actions, and workflows. It records source
trajectory IDs and step numbers, extracts observed interface controls, follows
adjacent state transitions, and supports OCR and visual similarity when local
screenshot files are available. It can be paired with the server's model-aware
hybrid recall and an optional local cross-encoder.

```python
from aikoql.experience import (
    EvidenceController, ExperienceIndex, ExperienceRetriever, native_memory_query,
)

# client is an existing authenticated server-mode Agent or McpClient.
# embed_query returns a vector from the embedding model used by stored Memory KOs.
index = ExperienceIndex()
index.insert(trajectory)  # id, goal, outcome, and chronological states
controller = EvidenceController(controller_base_url, controller_api_key, controller_model)
native = native_memory_query(client, embed_query, embedding_model)
retriever = ExperienceRetriever(index, controller, None, native)
evidence, diagnostics = retriever.query(question)
```

Keep each index within the same tenant and authorization scope as its native
memory client. Treat agent thoughts as unverified, use returned observations
as evidence, and persist the projection explicitly with `index.save(path)`.
Install the `experience` SDK extra for local cross-encoder and image support;
OCR also requires a local Tesseract executable. The controller API is an
explicitly configured external inference dependency and receives candidate
evidence, so use a provider appropriate for the projected data.

Generic evidence from conversations, documents and other authorized sources can
be indexed using `insert_records(source_id, records)`. Each record can carry
verbatim text, a source locator, a timezone-qualified observation timestamp,
entity labels, and modality. Source IDs remain distinct from individual
passage IDs. `search_sources` ranks distinct sources using whole-source and
passage-level search. Whole-source lexical search is the default when a
semantic ranker is unavailable. An optional `semantic_ranker(query, passages)` scores
bounded candidate excerpts; `search_observations` accepts explicit half-open
time bounds for timestamped records. Uncertain or undated records are excluded
from time-bounded searches.
`append_records(source_id, records)` atomically adds new observations to an
existing generic source, consolidates replays with stable timestamp and locator
or image-content identity, retains older observations and refreshes the
source-level retrieval index. Identical undated text can represent separate
events and is preserved.

`native_experience_query(client)` retrieves first-class experience KOs via
`find_experiences` with `mode="evidence"`. This exposes observed actions, outcomes,
lessons and their provenance under the kernel's existing authorization and
validity checks. Procedure reuse continues to use the default `reuse` mode.
The generic `native_memory_query` adapter admits explicitly private or shared
Memory KOs; use the dedicated native memory search for authenticated session
scopes or older records with undeclared scope.

`ExperienceRetriever(..., controller_policy="adaptive")` conditionally calls the
controller; `controller=None` works with local and native evidence only.
Diagnostics expose retrieval coverage and provider failures. Coverage is a
lexical diagnostic rather than a calibrated probability of correctness.

For visual evidence, configure `ExperienceIndex(..., visual_encoder=ClipVisualEncoder(model, revision))`
using a pinned model revision. Images must reside inside the configured source
root. The index stores model-scoped, normalized embeddings and supports
`visual_text_search` and `visual_search`; the existing screenshot fingerprint
remains available as a fallback. `EvidenceVerifier` accepts provenance-bearing
passages and a local `NliEvidenceScorer` and reports supported, contradicted,
conflicted or insufficient evidence. Calibrate support and contradiction
thresholds on the intended domain before using these verdicts for abstention.

### Native experiential evidence (P0)

`NativeExperienceStore` in `aikoql.experience` uses the kernel's
`append_memory_evidence` and `search_memory_evidence` tools. It stores source
observations as knowledge objects with immutable event identities, versioned
provenance and model-specific vectors. It also exposes `append_document` for
committed native OCR pages/entities and `append_image` for image embeddings.
Document projection creates a private owner-scoped snapshot of content the
caller can read. Source ACL changes do not retroactively revoke that copy.
Manage its evidence retention through the native memory lifecycle.
Use revision-pinned embedding model names and the same encoder for documents,
images and queries in each relevant embedding space.

The native writer is owner- and tenant-scoped. The same batch ID with the
same content returns its original receipt. Changing a batch or explicit event
identity fails atomically. Anonymous events remain distinct across batch
ordinals. An observation can be forgotten; a tombstoned explicit event
remains spent. Legal erasure removes the observation, allowing a new batch to
re-ingest its identity. Batch receipts retain historical inserted and duplicate
counts and do not restore forgotten observations. Native evidence supplied by
callers is untrusted and is never independently verified by retrieval.

```python
from aikoql.experience import NativeExperienceStore

memory = NativeExperienceStore(client, {model_id: embed_query})
receipt = memory.append_records("capture-001", [{
    "source_id": "case-123", "event_id": "page-2-turn-5",
    "content": "The application was received Monday.", "modality": "ocr",
    "observed_at_ms": 1760000000000,
    "evidence": [{"source_artifact": "case-123", "location": "page 2",
                  "method": "doc_extraction"}],
    "vector": {"model": model_id, "values": embed_passage("The application was received Monday.")},
}])
results = memory.search_sources("When was the application received?")
# Reuse the stable opaque source_key for subsequent source-specific searches.
source = memory.search_sources("", source_key=results[0]["source_key"])
```

Lexical retrieval uses Porter stemming for alphabetic Latin terms, Latin accent
normalization and adjacent phrase matching for hyphenated or underscored
identifiers. Query normalization is consistent with the indexed evidence; the
per-query normalization cache is bounded. Model-specific dense channels use
independent ranks, so scores from different embedding spaces are never compared
as raw similarities.

The native source ranker currently uses a bounded exact scan (100,000 visible
owner records and 64 MiB retained input). Appends reserve capacity conservatively
before commit to keep existing evidence and receipts retrievable. Model execution is supplied by the
configured SDK encoder. Dedicated native ANN/source indexing is a scalability
follow-up. The REST equivalents are `POST /api/v1/agent/memory-evidence-store`
and `POST /api/v1/agent/memory-evidence-search`.

#### Native memory P1: indexed retrieval and contextual assessment

Repeated searches now use a store-local, bounded inverted index of normalized
terms, phrase positions and model-specific vector postings. The index is scoped
to the complete calling subject and current journal/authorization generation.
A policy or evidence change invalidates the snapshot. Property-bound readers
and field-encrypted stores use the exact, freshly authorized reference path.
Only ranked passages are materialized on an index hit. Hybrid scoring still
uses the same source/passage BM25 and model-specific dense ranks as the reference
path; vector scoring is exact within each matching model and dimension.

The index is process-local and rebuilt after journal changes or restart. The
128 MiB index capacity and existing owner record/scan capacity protect the
worker; it is not a persistent ANN index.

```python
search = memory.search_with_diagnostics("when was the application received?")
anchor = search["sources"][0]["passages"][0]["koid"]
context = memory.walk_context(anchor, max_hops=2, max_nodes=16,
                              entity_branches=2)
```

Context edges use the recorded observation timestamps (`previous`, `next`,
`same_time`) or explicit visible entity labels (`shared_entity`). Undated rows
are excluded from chronology, bounds are half-open, and equal timestamps do not
assert an earlier/later relationship. Entity traversal uses a total probe
budget and a bounded hop/node count. The links provide context and do not infer
causality or independent verification.

To assess a claim, use a pinned NLI model and calibration policy fitted on
representative validation data. When a threshold is `None`, that verdict is
disabled. The SDK forwards complete, eligible observations and the native
kernel checks their current authorization and version before applying the
policy. Oversized or incomplete evidence is skipped rather than truncated.

```python
passages = [p for source in search["sources"] for p in source["passages"]]
assessment = memory.assess_claim("the application was received Monday", passages,
                                 nli_scorer, calibrated_policy)
```

The policy returns `supported`, `contradicted`, `conflicted` or `insufficient`.
This is a diagnostic based on caller-supplied model scores; it does not change
the stored evidence's trust or epistemic status. Policy objects identify an
immutable model revision and may include a 3-by-3 log-probability calibration
matrix and bias. The corresponding MCP tools are `walk_memory_context` and
`assess_memory_evidence`; REST routes are `POST /api/v1/agent/memory-evidence-context`
and `POST /api/v1/agent/memory-evidence-assess`.

### Optional procedural evidence sufficiency

Use the pinned extractive answerability scorer when deciding whether retrieved
observations provide enough evidence to answer a procedural question. Supply a
threshold calibrated on representative, independent development cases and use
only authorized observations as input.

```python
from aikoql.procedure_sufficiency import ProcedureAnswerabilityGate

gate = ProcedureAnswerabilityGate(threshold=5.225430250167847)
decision = gate.evaluate(question, authorized_observations)
if decision.should_abstain:
    answer = "Insufficient observed evidence to answer."
```

The example threshold was selected on the authored workflow development split.
It is a starting point for similar controlled workflows. Calibrate separately
for other domains and for questions requiring evidence from multiple sources.
The model is loaded lazily from the local cache by default. To download the
pinned model explicitly, construct the gate with `local_files_only=False`.
The module is opt-in and does not change standard retrieval or answer handling.

### Controller policy experiments

`ExperienceRetriever(..., controller_policy="adaptive")` retains the established
policy. Opt-in experimental policies are `rerank_only`, `margin`, and `none`.
The margin policy uses the relative separation of the two best actual SQLite
FTS BM25 scores and the question-token coverage of the first three candidates.
The default experimental thresholds are `controller_margin=0.15` and
`controller_min_coverage=0.5`. When evidence is sparse or ambiguous, the policy
invokes planning and listwise reranking. The returned statistics distinguish
the number of planning and reranking calls.

### Selective experiential lexical retrieval

Planning policies reuse the initial lexical ranking when fusing rewritten queries.
An intervening index write invalidates the snapshot and triggers a fresh search.
For non-planning policies, `ExperienceRetriever(..., controller_policy="none",
lexical_policy="rare12")` optionally selects up to 12 of the least frequent
matching terms using SQLite's actual document frequencies. Sparse results fall
back to the full query. The broad lexical policy remains the default. The
retrieval statistics expose the selected term count and fallback decision.

### Legacy memory lexical backfill

The platform administrator can preview one bounded primary-only maintenance
page using the `memory_lexical_backfill` MCP tool with `dry_run: true` or the
authenticated REST endpoint `POST /api/v1/admin/memory-lexical-backfill`.
For example, with an existing administrator token in PowerShell:

```powershell
Invoke-RestMethod -Method Post `
  -Uri "$base/api/v1/admin/memory-lexical-backfill" `
  -Headers @{ Authorization = "Bearer $token" } `
  -ContentType 'application/json' `
  -Body '{"dry_run":true,"target_tenant":"example-tenant"}'
```

Omitting `target_tenant` selects only the untenanted scope. Preview defaults to
no writes and returns a continuation cursor, counts, and estimated payload.
Pass the cursor as `after` to preview later pages. Setting `dry_run:false`
applies one page and atomically saves its tenant checkpoint. Repeat the same
request until `done` is true. Set `restart:true` to explicitly start a fresh
scan (including a preview). Each page examines at most 128 records and writes
at most 4 MiB of derived lexical payload. Canonical evidence and journal
semantics are unchanged. The primary revalidates the head, writer provenance,
and authorization under the commit guard, so erasure cannot be undone by stale
prepared work. The operation refuses standby, fenced, scoped-administrator,
property-bound and field-encrypted maintenance contexts. Existing readers may
continue to use canonical fallback during migration.

### Default deterministic native query routing

The `find_similar` MCP tool and Python SDK can select an execution strategy
without a model-based router. Omitting `route` selects `auto`. Existing explicit
`fusion` choices and legacy requests outside the routed `k` range (1-100) retain their established execution path when `route` is omitted.

```python
client.find_similar(text="Find dependencies for Invoice ZX", route="auto",
                    linked_entities=[invoice_koid], rel_type="references")
client.find_similar(text=invoice_koid, route="auto")
client.find_similar(vector=embedding, route="vector", embedding_model="model@revision")
```

Available routes are `auto`, `exact`, `vector`, `hybrid`, `graph`, and
`hybrid_plus_graph`. Automatic routing uses exact KOIDs, whole-word aliases,
deterministic relationship cues. The alias matcher is built from up to 16
caller-supplied candidate KOIDs after checking their current readable stored
names and aliases. An exact identity lookup bypasses embedding and similarity;
a graph-only request uses authorized indexed adjacency. Hybrid combines lexical
and dense retrieval when a vector is available. Automatic Hybrid then checks
query-linked and current graph-backed top-three hits. Two distinct linked seeds
or relational/comparative intent can trigger one-hop enrichment. Automatic
enrichment keeps the flat ranking intact and returns additional evidence in
`graph_context`. Explicit `hybrid_plus_graph` retains reciprocal-rank fusion. Unresolved auto
routes and empty graph-only or graph-enriched auto results fall back to hybrid. Vector-only requires an explicit override.

Graph routing is limited to one hop and at most 100 returned candidates. The
current adjacency API materializes a seed's readable edges before the candidate
cap, so high-degree nodes may still be expensive. Routing diagnostics include
requested, selected, and effective routes; fallback; embedding and candidate
counts; and resolution, graph and similarity timing. Automatic routing is the default for `find_similar`. Explicit `hybrid`, `vector`,
`graph`, and other route overrides remain available. Existing memory/controller,
persistent lexical, and BEIR defaults are unchanged.
