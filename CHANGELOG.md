# Changelog

All notable changes to aikoql are recorded here, newest first.
Format: <https://keepachangelog.com/>-inspired, but terser. This file starts
at v0.1.19 (the last pre-launch tag); older history lives in the git tags
(`git log v0.1.0..v0.1.19`).

## [Unreleased]

### SDKs: one rule for a JSON-RPC error code (breaking for Python callers comparing `code` to an int)

In all five SDKs a JSON-RPC `error.code` is the protocol number only when it is a JSON integer within ±(2^53-1), the range every SDK reads exactly: `-32602.0`, `1e3`, a string, `true`, `null` or a larger number such as `9007199254740993` is none (TypeScript used to round it). The error's code is `data.code` when the server names one, else the number in decimal, else `INTERNAL`; the number is kept separately (Go `RPCCode`, Python `rpc_code`, TypeScript `rpcCode`, Java `getRpcCode()`, Rust `rpc_code`). Python's `McpError.code` is now always a string (it was the int for a protocol error): compare `rpc_code` instead. A tool result whose `isError` is `0`, `0.0`, `"false"` or `1` is malformed in every SDK (Python read `0` as success). Rust: `McpError.rpc_code` is `i64` and `McpError.leader` is `Option<Box<str>>`. A frame whose `error.code` is past every integer limit (400 or 5000 digits) is still the answer to its request: Python and Rust used to drop it as noise and wait for the deadline. `-9223372036854775808` is no number (Java and Rust took it as one). A success reply holding a number f64 cannot hold (`1e400`, a 400-digit integer) is never dropped: Rust used to wait for the deadline, and now fails the call at once (`INTERNAL`). A tool payload holding such a number is malformed in every SDK, where Python and TypeScript handed back `inf`/`null` and Go and Java the raw value. Python parses a frame with the plain parser first and retries with the lenient integer hook only when that fails (an integer-heavy frame: 35 µs against 80 µs with the hook always on). Pinned by the shared corpus (`rpc_codes` k14–k32, `tool_envelope` t33–t36, `response_id` b01–b02, `tool_envelope` b03–b05; the review's shapes b06–b10: a message past f64, a long-mantissa payload, a non-JSON `Infinity`, a `jsonrpc` past f64).

### Server: every tenant refusal is audited, and audit lines repeat only plain caller text

A REST 403 for a tenant the user may not use, a TCP `session/init` naming a tenant, roles or an agent, and a foreign tenant on `resources/subscribe`, `resources/unsubscribe`, `notifications/subscribe`, `notifications/unsubscribe`, `notifications/ack` or `koql/unsubscribe` (now refused `ACCESS_DENIED`, as `koql/subscribe` was) each append exactly one audit line. `session/init` with `run_id: ""` is refused `INVALID_ARGUMENT` on every transport. An audit `tool` label that is not 1 to 64 chars of `[A-Za-z0-9_:./-]` is written as `<invalid>`, and the audit records a refused tenant only when it is plain, else `<not plain>`. Refusal replies repeat no caller text: a foreign-tenant ACCESS_DENIED names no tenant, an INVALID_ARGUMENT for an undeclared argument no longer names it (it lists the arguments the tool takes), an UNKNOWN_TOOL no longer names the tool ("unknown tool; tools/list names the tools this server offers"), and an unknown JSON-RPC method is answered -32601 "method not found" without repeating the method, audited once (`denied:unknown-method`); a request (with an id) to a `notifications/` method the server does not handle is such an unknown method, where it used to get no reply at all. An unknown evidence `method` is refused with "unknown evidence method (it takes: ...)" listing the accepted methods, without repeating the value sent. Labels and outcomes are listed in `docs/error-codes.md`.

### SDKs: a late identity reply never restores an older identity

In all five SDKs a `session/init` (or `initialize`) reply whose request was sent before the latest `initialize`, or before the request the current identity came from, no longer replaces `identity()`.
### `key roll-deks` rotates every time

A second `aikoql key roll-deks` used to report `rolled: true, objects: 0` and mint nothing. Every completed roll is now a real rotation: it mints a new generation of data keys and moves every encrypted field to it, so an operator who rolls after a suspected leak gets new keys each time. A roll that stopped part-way (a crash) is still resumed by the next run under the same generation. Every retired generation is kept, newest first, so the history it encrypted stays readable, and `key rotate` rewraps them all. No generation is ever retired; the output reports `generations_kept`.

### Legacy governed ciphertext: only real ciphertext counts

`key migrate-governed` and `key roll-deks` counted any governed value that started like field ciphertext, so a plaintext value one tenant published or deployed through the kernel API blocked the migration and the roll for every tenant. A value now counts only when an existing key opens it (the record's tenant, then the default key). Values that open under no key are listed as `unopened` and block nothing. A legacy record of another governed type no longer stops the migration: it is listed as `legacy_kept` and stays readable by id. A record written under the default key for a tenant migrates. The kernel refuses an encryption policy on a governed type, and the roll never versions a governed record or a tombstone.

## [0.5.2] - 2026-11-18

### Java SDK: results are readable by consumers

`Json.Value` and `Json.parse`/`dotGet`/`jsonStr`/`stringify` are now public. Before, an app outside `com.aikoql.client` could call `remember()` but could not read the `koid` it returned. Pinned by `PublicJsonApiTest`.

### Known gap: `forget` with `mode: "erase"` is a logical removal

An erased object is unreachable in the live store and in a restore, and the audit chain records the erasure, but its original bytes stay in the storage engine's write-ahead log, and so in every archive snapshot, until the log
is rotated by a memtable flush (a small store never does; a checkpoint, a compaction and a restart do not), even after `aikoql archive-prune --keep 1`. The tool description now says so. Removing a whole tenant's data, backups
included, means destroying its instance and its archive. A physical purge needs a storage-engine change (flush and rotate on erase, or per-tenant keys). Pinned by a test in `replication_failover.rs`; see `docs/CRM-MULTI-TENANT.md`.

### Tokens are added and revoked while the server runs

`AIKOQL_TCP_TOKEN_FILE` now holds one token spec per line (a file of one spec works as before; blank lines and lines starting with `#` are skipped) and is re-read every two seconds while the server
runs. Add a line and that token is admitted; remove it and it is refused, and what it already opened ends: MCP over HTTP looks the token up on every request and closes its event stream at the next wake (at most the 15 s keep-alive); the line TCP and
native protocols check before each request and every 200 ms while idle, so a client that only listens is closed too; the replication leader checks on every pass of its send loop, so a standby whose token is
removed stops receiving the database and is refused when it reconnects. A malformed, empty or unreadable file changes nothing and the log says only that it was not applied, never the file's text. One table serves every transport
(it was parsed three times). A file that is bad is reported once, not every two seconds. Not reloaded: tokens given as `--tcp-token` flags (use the file), and the token a standby presents to its leader
(`AIKOQL_REPLICATION_TOKEN`, set at its start). OAuth grants over MCP-HTTP were not examined here.

### Tenant isolation: a tenant-isolation probe found and fixed six problems (breaking for tenant tokens that used server-wide tools)

A new integration suite, `crates/services/api/mcp/tests/tenant_probe.rs`, runs a real server with two tenants and an operator and has one tenant call every tool in the registry against the other's data. It
found, and this release fixes: (1) `memory_search` with `memory_dir` set to the server's own memory directory read every tenant's memory files past the access control, so a tenant could read another tenant's
private memories; (2) every tenant's memory files shared one directory keyed by name, so two tenants' same-named memories shared a file (the later write replaced the first tenant's file, a delete removed it); (3)
`backup`, `restore`, `list_backups`, `verify_backup`, `storage_stats`, `storage_compact`, `storage_checkpoint`, `constraint_diagnostics`, `metrics`, `audit_report`, `compliance_report` and `evidence_pack` answered a
tenant-scoped token (a tenant's `admin` listed every tenant's object ids, a tenant's `operator` could restore the whole database); (4) `register_schema` and `index_create` let any tenant change store-wide
registries (an enforced check blocked another tenant's writes, a unique constraint answered "does this value exist in another tenant", an index reported another tenant's row count); (5) agents of one tenant could read each other's private memories through the raw file search (`memory_dir`), copy them with `memory_update`, and delete each other's mirror files; a network caller no longer uses the file search or the file fallback, and deletes only memories it owns; (6) `health` returned the store-wide
object count to a tenant (it keeps `journal_seq` and `audit_hash`: `AS_OF JOURNAL` and a client's knowledge revision are built from them, so those two stay a documented residual). Also: `check_triggers` (it replayed the whole journal and fired every tenant's triggers) is now a server-wide tool, and a trigger's program runs as
the tenant that deployed it, firing only for that tenant's objects (it used to run as an unscoped admin whoever deployed it).

**Behaviour changes.** A tenant-scoped token (`--tcp-token TOKEN:TENANT:ROLES`) is now refused the tools listed in (3) and (4), and `check_triggers`, whatever its roles; use an untenanted operator token for them. `health` for a tenant
omits `object_count`. A tenant's memory files are written to `<memory dir>/tenants/t-<tenant>/` (the tenant id is percent-encoded to a safe directory name; the `t-` keeps a tenant named `con` or `nul` from being a Windows device name), and a network tenant
naming `memory_dir` is confined to that directory; a caller with no tenant keeps `<memory dir>/<name>.md`. **Upgrading:** files that tenants wrote under an older version stay at the top level of the memory
directory, are no longer written by tenants, and are imported at start as untenanted memories that no tenant can read (checked). `docs/CRM-MULTI-TENANT.md` has the token model, what was probed on which
transport, and the residuals.

### `memory_search` takes an optional `mmr_lambda`

`mmr_lambda` (a number from 0 to 1; anything else is an error) sets the diversification for one call: 1 keeps score order, 0 is pure novelty (a near-duplicate of a memory already returned is pushed down). Without it nothing changes: MMR at 0.7 where it applies (no reranker, and the entity walk did not reorder), none after a rerank or a walk reorder. Through the server on HippoRAG's sets, forcing 0.7 on top of the shipped ranking lowered recall@2 by 6.0 points on HotpotQA (p < 0.0001), 2.0 on 2Wiki (p = 0.0001) and 1.2 on MuSiQue (p = 0.07), and on LongMemEval-S it cost the strong tier 8 questions of 120 at all-evidence-in-top-5 (p = 0.008) and the default tier 3 (p = 0.25); 0.3 cost 7.5 to 9.4 points of 2Wiki recall@2. So the default skip is kept. What MMR is for, keeping near-duplicate memories from crowding out distinct ones, is not measured by any of these sets (`benchmarks/results/hipporag-comparison/paired-recall-tests.txt`, `longmemeval-three-tiers.txt`).

### Entity vectors in a snapshot are stored as half-precision binary

Indexes made from now on keep entity embeddings as an `entity_embeddings_f16` binary property (2 bytes a float, instead of about 11 as JSON text): the vector data is at least 5x smaller, and indexing `crates/ingestion` produced a 14.8 MB database against 33.7 MB. Rankings were identical on 15 of 15 test questions. Older indexes still load; a server older than this version reads a new index as keyword-only.

### Embedding models that pool with the first token (bge) now work: `--embedding-model BAAI/bge-small-en-v1.5`

The local embedder mean-pooled only. `model install` now reads a sentence-transformers model's `1_Pooling/config.json` and records
`pooling` (`mean` or `cls`) in the install's manifest; the embedder uses it (an install without the record stays mean-pooled). Checked
against sentence-transformers' own vectors for `BAAI/bge-small-en-v1.5`. The default embedder is unchanged (all-MiniLM-L6-v2): with the
reranker and the entity walk in front, bge-small, bge-base, bge-large and gte-base all land within about 1 point of MiniLM on recall@5
(dev split, `benchmarks/results/hipporag-comparison`), so a bigger default would cost compute for no gain. A strong embedder matters for the
reranker-free tier below. A first-token-pooled install is filed under its own identity (`BAAI/bge-small-en-v1.5@cls`), so its vectors never
mix with mean-pooled ones (re-embedding happens at the next start); `model install` fails, rather than guessing the mean, when a
sentence-transformers repo's pooling config cannot be read or names a pooling the engine does not implement.

### A strong-embedder tier without a reranker: `--text-weight`, and the entity walk with no reranker

`--text-weight W` (`AIKOQL_TEXT_WEIGHT`, `[embedding].text_weight`; default 1.0, which is the unchanged fusion; 0 = vectors only; negative or
non-finite is a config error) sets how much the keyword list counts when a search fuses it with the vector list. With no reranker the
entity walk still runs: the first stage's top three stay, the walk's best find is fourth, the next two hits follow, and below them the first
stage's order is fused with the walk's, so a ten-result search keeps its recall. Recipe: `aikoql model install BAAI/bge-large-en-v1.5`, then
`serve --embedding-model BAAI/bge-large-en-v1.5 --rerank-model none --text-weight 0`, on a GPU build for the cost below. On HippoRAG's test
questions through the server (R@2 / R@5 / R@10) it scores HotpotQA 73.8 / 87.3 / 96.1 against 71.0 / 85.9 / 95.2 for the default tier, 2Wiki
62.4 / 75.5 / 85.4 against 63.5 / 74.9 / 89.5, and MuSiQue 41.5 / 57.4 / 69.5 against 43.7 / 58.4 / 68.8: equal on average recall@5 (73.4 against 73.1) but not uniformly: paired, it is better on HotpotQA at every rank (p < 0.05), worse on MuSiQue at recall@2 (p = 0.0006) and on 2Wiki at recall@10 (p < 0.0001). With a reader (DeepSeek, top-5 passages, 3,000 questions) its answers score F1 59.2 against 57.9 for the default tier (+1.3, 95% interval +0.1 to +2.5; EM p = 0.08): a small, borderline gain, from HotpotQA and 2Wiki, none on MuSiQue. On LongMemEval-S (120 questions) it is not significantly different from the default tier (all@5 90.8 against 89.2, all@10 95.0 against 98.3, p = 0.75 and 0.13). What it
changes is the cost. On the same Mac GPU (2Wiki, through the server) the default tier takes a median 400 ms a search and 59 ms a store and
the strong tier 110 ms and about 183 ms: searches 3.6 times faster, stores about 3 times slower (110-143 ms a search across the three sets, 183-211 ms a
store). On a loaded CPU the default tier's search took 0.9-1.1 s.
`recall` goes through the same retrieval, so the weight and `--rerank-model none` change it too; that was not measured. The reranker-free path with the small default embedder is much worse than the default tier (R@5 79.0 / 52.0 / 70.1 against 85.9 / 58.4 / 74.9, p < 0.0001 on every set): drop the reranker only together with a strong embedder. Not measured: the strong tier on a CPU. `docs/RETRIEVAL-TIERS.md` has the settings and the evidence.

### The local models can run on a GPU (opt-in build): `--device`, `aikoql model bench`

A build with `--features cuda` (NVIDIA, needs the CUDA toolkit) or `--features metal` (Mac) runs the embedder, reranker and entity
tagger on the GPU: `--device auto|cpu|cuda|metal`, `[embedding].device`, `AIKOQL_DEVICE` (default `auto`: the GPU if the build and the
machine have one, else the CPU; an explicit GPU that cannot be used is an error). The default binary is unchanged and CPU only.
`aikoql model bench` times each model on the CPU and the device and checks the device gives the same answers. Tested on Metal (an
Apple GPU: identical embeddings, rerank scores and entities to the CPU) and on an NVIDIA A10G under Linux (CUDA 12.8, compute capability 8.6: the same agreement, and per-call timings of 2.4 ms embed, 14.7 ms rerank over 30 passages and 2.3 ms tag, against 59.7, 648 and 68.1 ms on the CPU). CUDA needs a GPU of compute capability 8.0 or higher (RTX 30-series and newer); older cards do not build with the current candle. Windows is untested.
Models share a GPU one at a time, because overlapping them gave wrong entities on Metal. See `docs/GPU.md`.

### Entity linking for `memory_search` (installed by default, optional): a search can follow an entity two memories share

A bare `aikoql model install` now installs the embedder, the reranker and a small local entity tagger (`anckursingh/aikoql`, Apache-2.0, on
Hugging Face); `aikoql model install ORG/NAME` still installs just one model, so a user can install only some or another. A default install
therefore turns the reranker on (a search takes about 0.6 s longer; `--rerank-model none` turns it off and entity linking keeps working).
`AIKOQL_MODEL_AUTO_INSTALL=1` fetches the same defaults at server start, except a model you turned off or named yourself. The tagger is a
DistilBERT run locally on the CPU (or a GPU): no LLM, nothing leaves the machine; `--entity-model`, `entity_model` in the TOML, `none` turns
it off; with no model installed nothing changes. With it, `memory_store` and `memory_update` record the entities each memory mentions (as
integer ids in the same write, invisible to text search, the embedder and the reranker), and `memory_search` walks from the question's entities
and the best five hits: the reranker's top three stay, the walk's best find is fourth, and the walk's other finds are fused in below. Only
memories the caller may read and that are valid now take part (a superseded or expired memory neither returns nor carries the walk). Through
the server on HippoRAG's own test questions (R@2 / R@5 / R@10), against the reranker alone: HotpotQA 71.0 / 85.9 / 95.2 against 71.0 / 85.1 / 92.2,
2Wiki 63.5 / 74.9 / 89.5 against 63.1 / 70.4 / 73.1, MuSiQue 43.7 / 58.4 / 68.8 against 43.2 / 57.2 / 63.8: the top two barely move (one MuSiQue question lost), recall@5
rises on every set (significantly on 2Wiki and MuSiQue, not on HotpotQA, p = 0.19), and recall@10 (what a default call returns) rises by 3 to 16 points
(p < 0.0001 on all three). With a reader (DeepSeek, top-5 passages, 3,000 questions) the better recall does not become significantly better answers:
F1 57.9 against 57.4 for the reranker alone (interval -0.5 to +1.4, p = 0.66), while both beat BM25 by 5.5 to 6.0 F1 points (p < 0.0001) and sit about 20
points below reading the gold passages. On LongMemEval-S (120 questions, a different file from the first gate) it made no significant difference (all@5
89.2 against 92.5, better on 2 and worse on 6 questions, p = 0.29; all@10 98.3 against 96.7). Memories stored before the model was installed get their entities when the memory directory is next
imported (at start). `recall` and `compile_context` do not use it. The tagger was trained on one source (HotpotQA paragraphs labelled by
DeepSeek). HippoRAG's own LLM extraction (GPT-4o-mini, Llama-3.3-70B) put through the same walk scored within 0.2 points of the tagger on
MuSiQue recall@5, so an LLM at ingestion adds nothing for retrieval here. `docs/RETRIEVAL-ASSESSMENT.md` item 7 and
`docs/HIPPORAG-COMPARISON.md` have the whole study, including what failed.

### Optional cross-encoder reranking for `memory_search` and `recall`

`aikoql model install cross-encoder/ms-marco-MiniLM-L-6-v2` enables a reranking stage (`--rerank-model`, `rerank_model` in
the TOML, `none` turns it off; with no model installed nothing changes). It re-scores the top 30 fused hits. On HotpotQA
both gold paragraphs in the top 5 rose from 58.6% to 70.2% (top 10: 76.4% to 87.2%) at a median 600 ms per search against
57 ms; on LongMemEval-S all@5 was 93.3% against 90.0% without it (5 questions gained, 1 lost, p = 0.22: no loss, not a significant gain). Responses now carry `semantic` and `reranked_by`. MMR is skipped after a rerank. macOS builds use Accelerate.
Not shown for code or enterprise data; the model was trained on web passages.

### `memory_search` and `recall` fuse keywords and vectors, and match hybrid retrieval

Both tools ranked embedded memories by the vector list alone and used keywords only for memories with no embedding yet.
On HotpotQA (500 questions, 4,896 paragraphs pooled, the same text for every system) that found both supporting
paragraphs in the top 5 for 49.4% of questions against 58.6% for plain BM25+dense hybrid retrieval (paired test p < 0.001).
The two lists are now fused by reciprocal rank, with the keyword side given content words only (counting "of" and "the"
pulled the wrong memory up on paraphrased questions), and a memory with no vector yet still competes at its text rank,
so an agent still reads its own writes. Result: 58.6% against hybrid's 58.6% (p = 1.0), top 10 76.6% against 76.4%; on
LongMemEval-S (120 questions) all-evidence-in-top-5 went from 85.0% to 90.8% (dense 90.0%, hybrid 89.2%). Scores returned
by these tools are now fused rank scores, at most 1.0 and non-increasing. This brings memory retrieval level with hybrid
RAG; it does not put it ahead. An optional cross-encoder reranking stage (next entry) reached 70.2% on the same questions
(`benchmarks/results/rag-baselines/`, `docs/RETRIEVAL-ASSESSMENT.md`).

### `compile_context` finds more, four times faster, and says when it is keyword-only

Measured on AIKOQL's own 13,000-entity source at the default 2,000-token answer, on questions never used to tune
anything, with 0.5.1 and this build indexing the same frozen copy of the source and answering the same questions
(compared question by question): with the embedding model on, the right function is in the answer **64% of the time
instead of 44%** on 50 questions written from function bodies (10 found that 0.5.1 missed, none lost), and **97-98%
instead of 91-93%** on 600 questions generated from doc comments (41 gained, none lost). Without the model: 36%
instead of 30%, and 86-88% instead of 81-83% (32 gained, 1 lost). A new question takes **165-184 ms at the median
instead of 668-727 ms** (124-136 ms instead of 570-683 ms keyword-only). Indexing with the model takes the same time
(489 s against 486 s, side by side).
Task level, which is what an agent user cares about: a headless Claude Sonnet agent asked to find 24 functions from a
plain-English description, one run each, with file tools alone against file tools plus the `code` profile. Both found 22
of 24. With AIKOQL the median run took 2.0 round trips instead of 3.5, 34,000 tokens instead of 41,000 and 6.7 s instead
of 8.2 s, and cost 13% **more** in dollars per run (each run starts cold and writes the extra tool definitions to the
prompt cache). With the default 111-tool profile the median was 76,000 tokens and 21 of 24 found, which is why the
`code` profile exists. So on a 750-file project this is fewer round trips at equal accuracy, not a saving in dollars;
whether it pays on projects ten times larger is not measured (`benchmarks/results/agent-ab/`).
On SWE-bench Verified (25 issues in Django, SymPy and scikit-learn, 36,000-entity indexes) it did **not** help: finding the gold
file took 23/25 with file tools alone, 20/25 with the lookup at 2,000-token answers and 22/25 at 800 (all within noise),
and cost 24% more tokens at 2,000. So agents are now told to ask for 800 tokens and raise it only when needed. When the
tool was merely connected with no instruction, the agent used it in 1 of 25 runs, so the benefit is unproven there
(`benchmarks/results/swe-bench-localization/`). Long lookups are also 2.3x faster (2,115 to 928 ms) with identical ranks, the
`code` profile's description says what the tool is for, and `koid` is optional when one project is indexed.
What changed: (1) a question word found in few entity names counts for more than one found in hundreds ("tool",
"memory"); (2) the keyword ranking and the semantic ranking are fused by reciprocal rank (k=20) instead of adding
`lexical + 3 x cosine`, whose terms are on unrelated scales, so a strong match on either side is found; (3) a function
with no doc comment is embedded with where it lives, the types it takes, what it calls and the messages it carries,
and every entity by its name as words ("tool remember"), not the raw identifier; (4) the keyword scorer rules out
non-matching text without allocating (checked against the previous scorer on 20,000 random inputs: identical ranks).
**Re-run `ingest-dir` into a fresh directory** to get (3) and to make an older index readable by an agent at all (see the next section: older indexes belong to `ingest-dir`, not to the agent session).
Limits: one machine and one project (AIKOQL's Rust source; Python and TypeScript are not measured); the "blind" sets
are questions I wrote from function bodies, not real agent traffic; a third of those 50 questions still miss, mostly
functions whose body says little (a registry entry, a one-line wrapper); and I looked at the blind-B accuracy of the
final configuration once, mid-way, while timing it (no choice followed from it). A review then found that fusing by
rank gave equally-matched candidates different scores by their position, which silently disabled RET-003's rule
against an arbitrary pick inside a tie whenever a model was loaded; that is fixed (equal values share a rank), and the
figures here are from after the fix. Every number, with per-question
ranks, is in `benchmarks/results/code-kb/` (README there); `benchmarks/scripts/code_kb_bench.py` reproduces them.
A 0.5.1 server also dropped semantic ranking without a word when a question arrived while its model was busy with
background work: the first questions after a start could be keyword-only. It now waits briefly and retries, and every
keyword-only answer carries `semantic_note` saying why.

### The embedding model is the user's choice

Optional (without one, matching is by keywords) and configurable: any installed local model
(`aikoql model install ORG/NAME`, then `--embedding-model ORG/NAME` on both `ingest-dir` and `serve`), or an Ollama /
OpenAI-compatible endpoint (`--embedding-provider http --embedding-base-url URL --embedding-model NAME`, key from
`AIKOQL_EMBEDDING_API_KEY`). The default stays `all-MiniLM-L6-v2` (`nomic-embed-text` for the http provider). Fixed:
the http provider was compiled out of the shipped binary although `--help` advertised it; `serve` rejected an installed
non-default model as "not installed"; `ingest-dir` could use only the default. A model you name that is missing is an
error before any work, never a quiet substitute. The index now records which model made its embeddings, and serving it
with a different one falls back to keywords with a reason (the same size of model gives plausible, meaningless
similarities). The server also files each model's vectors under the model's own name (the default keeps its old one, so nothing is re-embedded on upgrade) and `recall` / `find_similar` search only the running model's, so a switch cannot mix two models' vectors in one search. An endpoint is identified by its model, never its URL: a URL can carry credentials, and the same model at another address is still the same model; the startup status and error notes show URLs without credentials or query. `--help` now states both defaults. On this project `multi-qa-MiniLM-L6-cos-v1` was within noise of the
default on questions written from bodies, so nothing was changed for it.

### The knowledge base `ingest-dir` builds is now usable by the agent that asks for it

Found by using AIKOQL as the code graph of its own projects. (1) `ingest-dir` stored everything under the
identity `ingest-dir`, while an MCP session runs as `mcp-agent`, so the first `compile_context` answered
`ACCESS_DENIED` and `find_similar` returned nothing: the ingested knowledge is now owned by `mcp-agent`.
Knowledge ingested by an earlier version stays owned by `ingest-dir`: re-run `ingest-dir` into a fresh directory.
(2) `compile_context` returned the useful markdown plus a structured `package` about three times its size:
`include_package: false` returns only the markdown (the default is unchanged). (3) The hint printed after
`ingest-dir` told you to run `compile_context` in `aikoql shell`, which only takes AikoQL queries: it now names the MCP
tool. New: `docs/AGENT-SETUP.md`, a guide any coding agent can follow to install, wire and index AIKOQL and use it
to look code up instead of grepping (the same usage rules ship as the plugin skill `skills/aikoql`).


## [0.5.1] - 2026-11-18

### Server paths named by a network caller stay inside the server's directories (security fix)

The memory tools (`memory_search`, `memory_store`, `memory_update`, `memory_delete`) accepted a caller-chosen
`memory_dir`, and `verify_backup` and `restore` accepted any backup path: over the network (TCP, HTTP MCP, native
protocol, REST) a caller could list and read `*.md` files in any directory the server process could read, write
`<name>.md` into any directory it could write, and verify or restore a backup from anywhere. Network sessions now
force `confine_paths`: a `memory_dir` must resolve inside the server's own memory directory, and a backup path
inside the database's directory, `..`, absolute paths elsewhere and symlinks that lead out included. The refusal
names the path and never echoes file contents. A local stdio server is its own trust boundary and keeps naming any
directory. This includes REST: every REST call is a network call, even on loopback, so a local REST user who
passed `memory_dir` outside the memory directory now gets a refusal (use stdio, or point `AIKOQL_MEMORY_DIR` at it).
Residual: the check and the later file operation are separate steps, so another process with write access to those
directories could race a symlink in between; nothing in the engine creates links, so in a hosted pod this is not
reachable through the API, but self-hosted operators must keep the memory and database directories unwritable by
other OS users. Checked: the other tools that take names or hosts (`document_ingest`, `reconcile`, the connector tools and
the `sources` endpoints) either never touch the server's disk by a caller-supplied path or take their addresses from
the operator's config, not from the caller.


## [0.5.0] - 2026-11-16

### Renamed: `aikoql-mcp` is now `aikoql` (breaking)

The binary and the cargo package are `aikoql` and the npm package is `@aikoql/aikoql`: `aikoql serve`, `npx @aikoql/aikoql` (the npm package is `@aikoql/aikoql`, under the aikoql org),
`cargo build -p aikoql` (the crate is not on crates.io: its dependencies are not all published; build from source with
`cargo install --locked --git https://github.com/anckursingh/aikoql aikoql`). Release assets are `aikoql.exe`, `aikoql-linux`, `aikoql-linux-musl`, `aikoql-macos` and
`aikoql-macos-arm64` (with `.sha256`). `--version` prints `aikoql <version>`. Unchanged on purpose: the MCP
`serverInfo.name` (`aikoql-mcp`) and the `aikoql-mcp ready` log lines, which clients and tests match; the
directory `crates/services/api/mcp`; the environment variables (`AIKOQL_*`). The old npm package `aikoql-mcp`
stays published at 0.4.0; run `npm deprecate aikoql-mcp "renamed to aikoql"`.

### Prepared statements: parameters are bound by the server (security fix)

The Python, Go and Java `prepare()/bind()` used to splice JSON-quoted text into the query with a plain
replace, so a value such as `zzz" OR name != 5 //` returned every document, and a legitimate `José` (sent
as `\u00e9`) or a backslash never matched. The `aikoql` tool now takes `params`; the SDKs send the query
with its `:name` placeholders plus the parameters, and the server binds them: a string is one literal
(refused if it holds a double quote, which the language cannot escape), a number, bool or null must stand
alone, a `:name` inside a string literal or comment is text, and the placeholder and parameter sets must
match exactly. Quote-free text, backslashes and non-ASCII now match as written. REST `POST /api/v1/aikoql` and the `koql/query` method take `params` and classify a bound `MATCH` as a read (both used to parse the unbound text, so a read with `params` was refused).

### Programs and agents: parameters can no longer change the query (security fix)
- `execute_program` parameters and an agent's `{{prompt}}` were pasted into the program text unescaped. The
  AikoQL lexer has no escape syntax, so a value containing `"` could close the string literal and add a clause:
  `who = Alice" OR name == "Bob` against `name == "{{who}}"` returned Alice and Bob. The query still ran under the
  caller's own roles and tenant, so it could not widen access, but a parameter could change a program's logic.
- Now a value inside a string literal may be any text without `"`; outside a literal it must be one number or an
  identifier path set off by whitespace, parentheses or commas; anything else is refused with an error (an agent run logs `REJECTED` for that skill and goes on).
  A value is never expanded again. **Behaviour change:** a program that passed free text or a quote through a
  parameter now gets an error. See `website/docs/guides/programs.md`.
- Docs corrected to match the code: a workflow is an ordered list of programs (not a DAG), a trigger runs a program
  when an event of its kind is seen (no condition; `type_filter` is stored but not applied), and an agent runs its
  skills and calls no model.

### Agent memory: identity, governance and what a read may return (#49) — behaviour changes
- **`viewer` is read-only in every mode.** Over MCP, the native protocol and REST a `viewer` token no longer
  writes without an enterprise licence (it used to be an uninterpreted role name in community mode). A security
  fix; if you gave a token the role `viewer` and relied on it writing, give it `editor`.
- **A token names its agent:** `--tcp-token TOKEN[:TENANT[:ROLE1,ROLE2[,agent=NAME]]]`. Two agents in one tenant
  are separate principals over TCP, the native protocol and Streamable HTTP, so a private memory stays private.
  An unnamed token keeps its old agent (`tcp-agent`; `http-agent` over HTTP).
- **A deployed Deny policy is enforced, and overrides ownership and admin.** Only an admin may deploy a Deny
  (an Allow stays a developer's and never grants); `condition` is recorded, not evaluated, so a conditional Deny
  always binds; policy and role objects are exempt so a `* * *` Deny can still be forgotten.
- **`agent_memory`:** rewriting a key now updates it (it used to answer `stored: true` and keep the old value),
  and the TTL runs from the latest write. The memory belongs to the caller's tenant.
- **Credentials are masked when a memory is read back:** `recall` and `memory_search` mask credentials and
  personal data; `get` of a memory object and `agent_memory` mask credentials (keys, tokens, passwords,
  connection strings). Personal data (email, SSN, card) is a separate policy and `get` still returns it.

### Data sources: schema discovery → canonical ontology
- `[[sources]]` in `aikoql.toml` names external databases (PostgreSQL, MongoDB, Neo4j, SQLite, ClickHouse) by
  an environment variable holding the connection string — never the string itself. Studio's **Data Sources**
  panel discovers a source's schema (read-only, bounded), records it as versioned knowledge
  (`aikoql:source`, `aikoql:source-table`, `aikoql:schema-run`), previews an ontology with **one class per
  table**, lets a person merge classes and publish, and imports chosen tables (postgres/sqlite/mongodb,
  row-capped, idempotent). Publishing merges into the manual ontology and never changes what a person wrote;
  schema drift is reported, not applied. `MATCH <Class>` reads every mapped source and translates `WHERE`
  property names through each mapping's `property_map`. New REST routes: `GET /api/v1/sources`,
  `POST /api/v1/sources/{discover,ontology,import}` (all admin). See `docs/SOURCES.md`.
- ClickHouse provider (`aikoql-clickhouse`): read-only, parameterised schema introspection over HTTP.
- Provider introspection: composite foreign keys, unique groups and schema namespaces (Postgres), foreign
  keys (SQLite), sampled field profiles (Mongo), schema procedures (Neo4j); capped imports.
- Ontology discovery from connector metadata proposes one class per container instead of one per source kind.
- Robustness: seeded fuzz and adversarial suites (`scripts/fuzz-sources.sh`).

### Ontology in practice: identity keys and links (docs/ONTOLOGY-IN-PRACTICE.md)
- **Identity keys** (`identities` on `POST /api/v1/sources/ontology`, proposed in the preview with evidence):
  a re-imported row updates in place and builds a version history even for a view; vanished rows are
  retired; an ambiguous or missing key is refused instead of collapsing rows.
- **Links** (`relationships`): "this column references that container's key", across sources, materialized
  as relationships at import and walked with `TRAVERSE`; unresolved references are reported, never guessed.
- **Assertions + `POST /api/v1/sources/resolve`**: rows of several sources become claims about one canonical
  entity; disagreements are `aikoql:contradiction` objects decided by a declared source rank.
- **Studio ontology workbench**: accept keys and links, declare source authority, and reconcile a class from the
  UI; the Ontology panel shows keys, links and authority per mapping and lists contradictions with the rule that
  decided them. The raw definition editor moved under *Advanced*.
- **Query fix (silent filter drop):** anything written after `RETURN` was ignored, so
  `MATCH DocumentPage RETURN * WHERE page == 1446` returned every page as if it were the answer. A statement
  must now end at its `RETURN` (one trailing `;` is allowed); a clause after it is an error that says it belongs
  before `RETURN`. Two test suites that had misordered `ORDER BY` / `GROUP BY` / `LIMIT` scenarios (never applied)
  were corrected.
- **Documents in the knowledge base:** `document_commit` / `document_uncommit` / `document_objects` and Studio's
  "Save to knowledge base": every page (the text itself), fragment, chunk, entity, relation and fact is stored and
  then read back and compared with the plan (`complete` only when every count matches; a page no chunk covers gets a
  supplemental chunk and is named). The Graph tab draws one saved document a page at a time with exact totals; Browse
  all lists every saved object. Compile is labelled a preview.
- **Saving a document also counts and prunes leftovers that name it:** an object of a document type that carries
  the document in its `document` property but lost its tag used to be invisible
  to the n-of-n, to pruning and to Remove, so a query could return objects the manifest never counted. The selection
  is now by tag or by `document` property. A leftover the saving user may not remove no longer fails the save: it is
  reported in the manifest (`unremovable`, and a named gap) and the save is not marked complete.
- **Readable ids and names for saved documents:** chunk ids read `<document sha-256>/chunk-0005` instead of
  `unknown/chunk-0005` (fragment ids and the evidence trail name their document too), and every saved page, chunk,
  fragment and fact has a `name` ("Page 5", "Chunk 6 · page 5: Alice Johnson works at…") that the graph and Explorer
  show. Chunk and fragment ids are derived from the document's content hash, so they are unambiguous across documents.
  Object ids change **once**: a document saved by the previous build gets new ids for chunks and fragments on its first
  re-save (the old ones are pruned); after that, saving again updates in place.
- **Ingestion fix:** a PDF of 10 or more pages that needed OCR could never be OCR'd (`pdftoppm` pads page
  numbers, the image was looked up unpadded); the cover page of a 1,446-page book failed with `ocr_partial`. OCR
  failures now carry tesseract's own message (`ocr_stats.failures`, the ingest response, Studio, the log).
- **`document_compile` is bounded** (`limit`, `max_text`; `truncated` reports every cut): a large book returned
  83 MB, more than a browser can hold. See docs/LOGGING.md.
- **Persistent server log**: `<db>.server.log`, size-rotated, appended across restarts, panics included;
  `[logging] file` / `AIKOQL_LOG_FILE` / `off`. See docs/LOGGING.md.
- A later publish now carries a key or link declared after the first publish (it silently ignored them).
- ClickHouse's "primary key" is a sort prefix, not an identity.

### Studio: a keyboard-first, accessible, routable console (docs/STUDIO-ENHANCEMENTS.md)
- **Navigation:** panels have addresses (`#/ontology`) — refresh, Back/Forward and pasted links work; grouped,
  always-labelled navigation (labels appear on keyboard focus on narrow screens), a skip link, a visible focus
  ring, reduced-motion support, muted-text contrast raised from 2.9:1 to 5.5:1 (WCAG AA).
- **Command palette** (Ctrl/Cmd+K): jump to any panel, run / explain / save a query, load saved or recent
  queries, copy results, sign out — with fuzzy ranking.
- **Results:** one table for every query — sortable columns, Copy / Download as CSV or JSON (spreadsheet-safe),
  row → Inspector, row count and elapsed time, nested values shown as JSON.
- **Never lose work:** the query draft survives a reload; named saved queries and a history of what ran;
  Ctrl/Cmd+S now saves for real (it used to say "auto-saved" and store nothing).
- **Light theme:** Auto (follows the system) / Light / Dark, applied before first paint; the editor and the
  graph follow it; every colour is a token, and both palettes are tested for WCAG AA.
- **Phones and tablets:** the navigation becomes a drawer under 800px, controls are touch-sized, inputs do not
  trigger a zoom, and no panel scrolls the page sideways at 390px (tables scroll inside the page).
- **One working tenant** in the header, applied to every panel and remembered; a panel can still be pointed
  elsewhere without moving where another panel writes.
- **Feedback:** toast notifications (live region; errors are alerts); one request helper, so a session that
  expired mid-write returns to sign-in for every verb, not just reads.

### Data sources: fidelity, suggestions and import for every kind
- **Neo4j and ClickHouse import** through `POST /api/v1/sources/import` (bounded, idempotent; Neo4j with the
  relationships between the selected labels, ClickHouse as one consistent streamed snapshot, replacing engines
  read `FINAL`).
- **Merge suggestions** in the ontology preview (confidence, evidence, property matches — advice only) and
  **property alignment** in a merge, so a canonical property such as `email` answers across Postgres and MongoDB.
  Studio lists them with **Apply this merge**.
- **Richer schema**: Postgres indexes (unique, partial, expression) and CHECK constraints; Neo4j indexes and
  uniqueness / node-key / existence constraints; ClickHouse engine, keys, skipping indexes, views and lineage.
  All are in the schema fingerprint and the diff; existing schemas keep their fingerprint.
- The schema KOs (`aikoql:source-table`, …) are now queryable: a hyphen is allowed inside a namespaced type name.

### Fixed
- Postgres import returned `NULL` for `numeric`, timestamps, `uuid`, `json`, arrays, enums, `inet` and `smallint`
  (the driver could not decode them into the requested type and the failure was swallowed): every non-native
  column is now read as text and parsed; the session pins time zone and date style.
- `MATCH Order` (and `Group`, `Update`, … — a table `orders` becomes the class `Order`) was a syntax error: a
  keyword is now accepted as an entity or property name where a name is required.
- MongoDB import ended silently at the first cursor error and reported a partial copy as complete; Decimal128
  was stored as its Rust debug form; `_id` was only inside the KOID hash.
- Mixed observed types (`Int32|String`) were typed from the first token; SCREAMING_SNAKE relationship types were
  named `m_d__w_o_r_k_s__a_t`; a ClickHouse materialized view's `.inner_id.<uuid>` table became a class.
- Neo4j import requests ignored the connector timeout and hung on a silent server.
- Neo4j connector: node labels and relationship types are escaped in Cypher (a label containing a backtick could
  inject a second clause — proven by a live test that deleted another label's nodes).
- REST: an unknown `/api/v1/*` path answered 500 instead of 404 (the default arm's "Not Found" did not match the
  status mapping).
- A source that accepts a connection and never answers can no longer hang a request: blocking driver calls run
  behind a deadline.
### Tenant chat ("Ask")
- `POST /api/v1/chat` and a Studio **Ask** panel answer questions from a tenant's knowledge with any
  OpenAI-compatible model endpoint (`[chat]` in `aikoql.toml`; unset = disabled, 503 / "No model
  configured"). The model may write one read-only `MATCH` query; otherwise the server retrieves within the
  tenant. At most 8 facts / 2000 characters reach the model, secrets redacted first. The server verifies
  every claim quotes a retrieved fact and attaches the evidence itself; anything else becomes an
  `UNKNOWN:` refusal. Each call writes an id-only audit line. `GET /api/v1/chat/status` reports
  `{enabled, model, reachable}`. See `docs/CHAT.md`; `scripts/chat-eval.py` scores a model.

### Large documents
- A multi-page document over an `[ingestion]` limit (`max_pages`, image/asset counts, image size, OCR time)
  is no longer refused: it is stored at once (status `processing`) and read in background batches of
  `max_pages` pages, with the limits applied per batch; a batch still over a limit is split in half until it
  fits, so only a page that cannot fit fails. `document_status`, `document_list` and REST report `batches_total`, `batches_done`, `pages_done`,
  every finished batch's result and a plain-language message; a failed batch is recorded and the rest kept
  (status `partial`). `document_compile` while processing returns 409 ("batch 2 of 5 is running — wait"),
  and afterwards compiles every batch in page order with the real page numbers. A server restart marks
  unfinished documents `interrupted`; uploading the file again finishes them. Documents within the limit are
  unchanged. Not split (still `limit_exceeded`): single-page documents — an image, CSV/TSV, HTML, text, a
  one-page PDF.
- Studio: an over-limit upload shows a notice ("This document is large … please keep this page open"), a
  progress bar and each batch's result as it lands, polling every 2 s; Compile stays disabled with an
  explanation until it is done, then a success message (or a readable partial/failure message). Polling
  stops when the document finishes or you leave the Documents panel, and resumes when you come back.

### Fixed
- PDF table cells of the extraction-quality ratchet and `table_detection` now skip unless `pdftotext` supports
  `-tsv` (`pdf_words_available()`), not merely exists: the Windows CI runner has a `pdftotext` that scored 0.000.
- Studio Knowledge Explorer showed "No objects of type aikoql:document found" for a type that has objects:
  `/api/graph` did not percent-decode its `type` and `tenant` filters, so any type containing `:` never matched.

### Document extraction quality
- The held-out entity corpus is now the official target: frozen by SHA-256, its `*_holdout` metrics are the
  named gates, and a test fails if a held-out name is hard-coded in the rules. The Linux CI job installs
  poppler-utils so the PDF table-detection cell of the ratchet runs in CI (verified locally: the whole
  ingestion suite passes with poppler present and tesseract absent).
- Seeded fuzz and generated-accuracy tests (`tests/fuzz_accuracy.rs`): random text, word boxes and mutated
  XLSX/PPTX/CSV/PDF/PNG bytes must never panic; generated grids are recovered cell for cell (300/300,
  accuracy 1.0), generated prose never yields a table, generated people/organisations/places are typed at
  precision and recall 1.0, and every single-digit IBAN corruption is rejected. It found a real bug: word
  boxes with extreme coordinates overflowed table detection; such boxes are now ignored.
- Typed entities without a model: the default analyzer types organisations (legal forms and
  organisation nouns), people (honorifics, name particles, common given names) and places (a built-in
  gazetteer), and recognises money, email, URL, phone, IBAN (checksum-validated) and percentages, plus
  "12 May 2025" / "15/09/2025" dates. Names no longer run across commas, honorifics or line breaks, and a
  bare two-word phrase is no longer guessed to be a `Person`. Entity evidence carries extractor `rules`,
  model `rules-v1` and a text span.
- Tables are detected in PDFs (from the text layer's word boxes; needs poppler's `pdftotext`) and in
  scanned images (from Tesseract's word boxes) and reach compile as structured tables with cell-cited facts.
  Skewed scans are not handled yet.
- New formats: XLSX (each sheet a table), CSV/TSV (delimiter sniffing, quoted fields) and PPTX (slide
  text, speaker notes, tables, pictures). Uploads are classified by file extension when the browser
  sends a blank or legacy type; Studio's file picker lists the supported formats.
- Extractors sit behind a `DocumentExtractor` / `ExtractorRegistry` seam (`extract_document` unchanged).
- Ingestion limits in a new `[ingestion]` config table: `max_pages`, `max_image_count`,
  `max_visual_assets`, `max_image_dimension` (read from image headers), `max_ocr_seconds` (per document),
  `enable_ocr`, `enable_visual_analysis`. A document over a limit is stored with status
  `limit_exceeded` and the reason; compiling it is a 400. New status `ocr_disabled`.
- The secret filter no longer redacts text containing "asia" (Asia Pacific, Malaysia) as an AWS key; it
  matches a whole AKIA/ASIA access-key-id token.
- An extraction-quality benchmark with hand-written ground truth (`extraction_quality_bench`) ratchets
  the numbers; `scripts/bench-vs-docling.py` compares with Docling when it is installed.

### Image documents
- PNG, JPEG, TIFF, BMP, GIF and WebP upload as one-page documents: the image is stored as an asset and
  Tesseract (when it is on the server's PATH; `pdftoppm` is not needed for images) supplies the text.
  Other `image/*` types (HEIC, AVIF, ICO, SVG) and zero-byte images are stored at ingest with status
  `ingested` and compiling them is a 400 (not a 500). An empty or `application/octet-stream` mime
  falls back to the file extension, and each OCR call uses its own work dir.
- New document status `ocr_unavailable` when no OCR tool could run (it was reported as `extracted` with
  no text). Studio says so on ingest, on the list badge and on the compile result, and shows how many
  characters OCR read. The compile result carries `extraction_status` and `total_chars`, and
  `document_list` carries `char_count`.

### Document upload hardening
- Image types no extractor reads (HEIC, AVIF, ICO) are refused at upload with "convert the image to PNG or JPEG".
- Re-uploading an image whose OCR was missing or failing re-runs extraction and updates the same document
  (`ocr_unavailable`/`ocr_partial` -> `ocr_complete`).
- `POST /api/v1/documents` answers 413 for a declared body over 64 MiB, before reading it.
- A tesseract run is killed after `timeout_secs` (default 120).

### Studio session cookie
- Password login also sets `aikoql_session` (`HttpOnly; SameSite=Strict; Path=/`, `Secure` behind an
  `X-Forwarded-Proto: https` proxy); Studio no longer keeps the token in script. A cookie-authenticated
  write must carry `X-Aikoql-Csrf` (403 otherwise); Bearer clients are unchanged. `POST /api/logout`
  ends the session and clears the cookie. A dead session on `/api/v1` now answers 401, not 500.
  The SSO hand-off still uses a Bearer token.

### Security

- **Studio escapes every untrusted value before it reaches markup**: stored
  KO fields, type/tenant names, ontology text, document metadata and API/compile
  error text (which echoes the query) were concatenated into `innerHTML` raw.
  218 lines now pass through `esc()`, inline handlers read `data-*` attributes
  instead of splicing values into JS strings, the graph tooltip is DOM text
  nodes, and an exhaustive unit-test lint fails the build on any new
  unescaped operand. Verified in a real browser against a hostile record.
- **Studio no longer puts the session token in a URL**: every request sends
  `Authorization: Bearer`; the audit export is a fetch + Blob download. The
  server now matches the header name and scheme case-insensitively. `?token=`
  still works for existing non-Studio clients.
- **Studio's scripts are vendored, not loaded from a CDN**: CodeMirror and
  vis-network are built from pinned versions into the binary and served at
  `/studio/assets/*` (works air-gapped). The Studio page carries a CSP that
  confines scripts and connections to its own origin, plus `X-Frame-Options`,
  `Referrer-Policy: no-referrer` and `nosniff`.
- **Studio has no inline script or inline event handler, and the CSP says so**:
  the 43 inline `on*=` handlers became delegated `data-click` / `data-change` /
  `data-input` actions against a closed allowlist, the application script is
  served from `/studio/assets/app.js`, and `script-src` is now `'self'` (an
  injected inline script is blocked, not just discouraged). A real-Chrome e2e
  (`tests/e2e/studio`, run by `scripts/prepush.sh`) clicks every control.
- **Tenant-confined ontology and schema discovery**: `discover_ontology` /
  `discover_schema` honour the call's `tenant` (the session forces it for a
  tenant-scoped caller): the kernel's tenant rule now confines the scan, where
  before every call ran as an unscoped admin and could read, and bake into an
  ontology, other tenants' data. A tenant's ontology is saved with its tenant
  and is never the process-wide compile registry. The unscoped admin keeps the
  platform-level view.

### Added

- **Per-tenant compile registries**: REST/Studio queries for a tenant compile
  against that tenant's own ontology (when it has one), else the global one.
  Held only for tenants that have an ontology, so tenant strings from callers
  never grow server state. (A tenant with none still falls back to the global
  ontology, which an unscoped admin discovery may have built from every
  tenant's data — a product decision, not changed here.)
- `discover_ontology` takes `preview: true` (the proposal, nothing written);
  Studio's Auto-Discover now shows the proposal and saves only on an explicit
  second click.
- `GET`/`POST /api/v1/ontology`: the active ontology exactly as the compiler
  sees it, and a save that validates the definition, updates the ontology in
  place under a CAS on `expected_version`, and republishes the registry.
- Kernel: class-scoped ontology properties (`ClassDef.properties`;
  `class_properties()` returns own + inherited), circular-inheritance and
  unknown-property validation; `nullable` now round-trips.
- Studio query editor: an AIKOQL tokenizer (not the PostgreSQL dialect) and
  completion for the live schema's types/properties and the active
  ontology's classes.
- `scripts/prepush.sh`: runs every CI gate that can run locally before a push.

### Fixed

- The semantic enricher no longer embeds (and so re-versions) an `Ontology`
  definition: it wrote version 2 about a second after every save, so the next
  save lost its compare-and-swap with `VERSION_CONFLICT`.
- Re-running discovery replayed the first result (fixed idempotency key); it
  now updates the scope's auto-discovered ontology in place and writes nothing
  when unchanged.
- Studio and the compiler could show/use different ontologies; both now use
  one selection (`active_ontology`).
- REST answers a lost CAS with `409 Conflict` and an invalid/incomplete
  ontology save with `400` (both were `500`).
- The Studio "Stream" button chunked client-side; it is now labelled so.
- `mcp_http` harness and the e2e dogfood/restart scripts no longer race
  (server readiness / process exit).

## [0.4.0] — 2026-11-03 (community launch: public repo, all registries)

### Security

- **Cloud KMS `install` (AG-31)**: `aikoql-mcp key install [DB]
  [--kms-region R]` wraps the master key under a new AWS KMS CMK
  (`alias/aikoql/<db>`) and replaces the key file with a pointer
  (`AIKOQL-KMS1` + ARN + key hash + ciphertext) — the KEK itself never
  changes, and AWS IAM gates every later open instead of the passphrase
  (a pointer file is detected at open, no config flag). The install
  verifies the unwrap through KMS before touching the local file, and
  the pointer's key hash fails a torn file closed. `key rotate` re-wraps
  a fresh key under the same CMK. Azure/GCP still return unsupported;
  ImportKeyMaterial (the CMK holding the key itself) is the BYOK
  upgrade path.
- **Login backoff survives restarts + per-IP layer (AG-52)**: the fail state persists to `<db>.login-backoff.json` (wall-clock lock-until, reloaded at serve) so a restart keeps its login backoffs; a per-IP failure layer (20 free, same doubling) sits in front of the credential check on `/api/login` and the OAuth sign-in so a username spray is refused before argon2 runs. `--trusted-proxy IP` (`server.trusted_proxy` / `AIKOQL_TRUSTED_PROXY`) arms `X-Forwarded-For` — the client address is the last XFF hop only when the peer is the proxy, the peer otherwise.
- **Stored content is fenced and trust-classed (AG-33)**: `remember` and
  `memory_store` accept a `trust` class of the content's source (`user`,
  `system`, `tool_output`, `web`, `document`; absent reads as
  `undeclared`). `recall` and `memory_search` return the class on every
  item, accept `trust` to filter by it, and wrap untrusted content in a
  nonce-carrying fence (`⟦untrusted <nonce>⟧ … ⟦/untrusted <nonce>⟧`,
  nonce in `fence.nonce`), so an embedded instruction inside stored data
  cannot be mistaken for the user's. The injection corpus (300 payloads,
  forged fence closers) keeps zero untrusted text outside its fence.
- **OAuth scopes narrow a token (AG-34)**: `mcp:read` reaches read tools
  only (and only `MATCH` through `aikoql`), `mcp:write` everything but
  admin, `mcp:admin` the login's admin role; `mcp` (what every grant had)
  is unchanged. The consent page says what is requested. Before, every
  token carried the login's full roles whatever the client asked for.
- **Real master-key rotation (AG-31)**: `aikoql-mcp key rotate [DB]`
  rewraps every data key under a new master key — nothing is
  re-encrypted, the old key file no longer opens the database, and a
  crash at any step recovers on the next open. The store's data key now
  lives, wrapped, in `<key_path>.store-dek` (existing databases keep their
  key; back up both files together). Before this, the rotation the
  scheduler job pointed at would have made the database unreadable (the
  store key was derived from the master key) — nothing called it.
- **Two threads encrypting the first object of a tenant could mint two
  different keys**, leaving one object under a key that was never saved.
- **The key-rotation job's shutdown hung**, and the job never rotated.

### Added

- **Community launch**: the repo is public (homepage
  https://www.aikoql.com) and 0.4.0 is published on every registry —
  npm `aikoql-mcp`, crates.io (`aikoql-native`…`aikoql-sdk`, 10 crates),
  PyPI `aikoql`, Maven Central `com.aikoql:aikoql-client`, and GHCR
  `ghcr.io/anckursingh/aikoql:0.4.0` (arm64; amd64 + multi-arch manifest
  pending).
- **Release binaries for four platforms**: macOS (arm64, x64) and Linux
  (gnu — glibc 2.31 floor — and static musl), each with a `.sha256` and
  a combined `checksums.txt` on the GitHub release; the npm wrapper
  downloads the platform binary and verifies its checksum. Windows exe
  pending.
- **Sigstore attestations**: the GitHub release carries PEP 740
  attestations for the PyPI wheels + sdist (offline verification);
  PyPI's index provenance is upload-time-only and cannot be backfilled,
  so 0.4.0 shows no provenance badge.
- **Usage counts persist under a head watermark (AG-32)**: each tenant's
  live object count is one 8-byte row under `__tenants/usage/<tenant>`,
  and a `(seq, ts)` head watermark rides every commit batch atomically
  with the rows, so a clean open loads the counts instead of decoding
  every head; a database without the watermark (an older binary) still
  rebuilds from the heads and writes both back.
- **Per-commit journal signatures (AG-30)**: when a server runs with
  `AIKOQL_AUDIT_SIGNING_KEY`, every journal event carries an Ed25519
  signature over (the previous event's signature ‖ its audit hash) — a
  chain anyone can verify with the public key alone, where dropping,
  reordering or tampering with a signed event breaks its successor and
  the chain's tail is the signed audit head. `evidence_pack` emits the
  `journal_signatures` stream, and `scripts/e2e-audit-verify.py` (run in
  CI's e2e-dogfood job) replays the chain with Python `cryptography` and
  rejects tampering. With `open_signed` (the serve path) the whole
  journal is in the stream — the catalog bootstrap signs from seq 1,
  anchored at zeros (a restart re-anchors the chain; recovering the
  anchor across restarts is the remaining shortcut).
- **Passphrase change (AG-31)**: `aikoql-mcp key change-passphrase NEW [DB]`
  re-wraps the master key file under a new passphrase — the master key
  itself never changes, so no data key moves and every object stays
  readable; the old passphrase no longer opens the database, and a later
  `key rotate` wraps under the new passphrase.
- **Data-key (DEK) re-encryption (AG-31)**: `aikoql-mcp key roll-deks [DB]`
  mints a fresh data key per tenant and re-encrypts every encrypted field
  through the journal (one committed version per object — the journal
  hashes the ciphertext, so a rewrite is a commit, not an edit). Both
  generations are persisted before the walk, a crash mid-walk resumes on
  re-run without swapping generations again, readers fall back to the
  previous generation, and a later `key rotate` rewraps the previous
  generation too so historical versions stay readable. A second roll is a
  no-op walk (returns 0) — a roll can be re-run but not repeated.
- **Composite range indexes + CBO range histograms (AG-21)**: a range
  over the FIRST property of a composite index now serves as a
  byte-prefix scan over the ordered tuple keys (the exclusive-successor
  upper bound keeps hi's suffix rows included), and `analyze` builds a
  per-property range histogram (quantile buckets over the index's key
  order) so the optimizer prices range filters and picks range indexes
  from an estimate instead of materializing every candidate at plan
  time — the exact-count probe remains the fallback when a property has
  no histogram.
- **Helm lint + render on every PR (AG-51)**: a new `ci.yml` job runs
  `helm lint deploy/helm/aikoql` and `helm template aikoql
  deploy/helm/aikoql` per push, so a broken chart template fails at PR
  time instead of waiting for the nightly kind gate (which only renders
  on schedule).
- **Framework-adapter async offload (AG-60)**: the async OpenAI Agents
  session methods now run their sync aikoql I/O on a worker thread via
  `asyncio.to_thread` (the langgraph.py shape), and both python adapters
  gained embedded-client gates over the positional client. Before, the
  Runner's awaits executed the client round trips on the event-loop
  thread.
- **Tenant usage rebuilds on open (AG-32)**: opening a kernel scans the
  heads and rebuilds per-tenant counters from each head's own
  `metadata.tenant` (tenant-less heads count under `default`) — a
  restart no longer empties the counters to re-learn as writes land.
  Before, `rebuild` existed but nothing wired it at startup.
- **ClickHouse competitor column**: the benchmark harness gains a sixth engine — ClickHouse 24.8 over plain HTTP (stdlib urllib, no new deps; MergeTree `ORDER BY koid`, full-scan `cosineDistance`, app-side RRF) — the OLAP shape of device-identity providers. Point write/transactions/graph carry honest `no_analog`; the report re-stamps with all 22+ cells oracle-correct on macOS ARM.
- **Error ergonomics (AG-05)**: every tool error now carries `hint` (what went wrong) and `next` (what to do) beside `code`/`message`/`retryable`/`suggestion`; the txn tools route through the shared envelope instead of a hardcoded INTERNAL. A hygiene gate drives every tool with empty args and asserts no isError result is a bare string.
- **Procedural memory (AG-14)**: `record_experience` materializes a carried `lesson` as a first-class `aikoql:lesson` KO beside the experience and returns both (`lesson_koid` in the tool response); `match_experiences` ranks outcome-weighted — successful procedures first, failures last, unclassified between.
- **Coordination primitives (AG-41)**: `claim_task` / `release_task` / `handoff_task` (kernel ops + MCP tools) — claims are a pipe-locked CAS with kernel-managed `claim_holder`/`claim_until` extensions, so a task is claimed exactly once and the loser gets CLAIM_CONFLICT; wall-clock leases expire on agent death, the holder re-claiming renews, and handoff transfers the claim and records an evidence-backed `aikoql:handoff` KO.
- **Hosted trial path (AG-62)**: `scripts/public-trial.sh` runs the verified Cloudflare-tunnel recipe in one command (tunnel URL into `AIKOQL_PUBLIC_URL`, generated admin password, connector URL printed, clean teardown); `deploy/docker-compose.yml` is the PaaS template — the image plus a cloudflared sidecar in the same network namespace, so the loopback-only serve surface is public without TLS keys and logins ride the tunnel's HTTPS.
- **Framework adapters (AG-60)**: LlamaIndex chat memory (`AikoqlMemory`), an OpenAI Agents SDK session (`AikoqlSession`), and Vercel AI SDK tools (`createAikoqlTools`) over remember/recall/forget — each gate-tested by its framework's upstream example against a live server (SimpleChatEngine + MockLLM, Runner.run, ai v7 tool contract)
- **Helm chart + kind failover (AG-51)**: leader+standby on the k8s lease with replication TLS, per-pod PVCs, PVC snapshot docs, and a nightly kind failover e2e (kill the leader, the standby serves writes, OAuth sign-ins survive)
- **Observability (AG-50)**: OTLP traces per tool call (`AIKOQL_OTEL_ENDPOINT`) and per-tool Prometheus counters + recall quality on the /metrics scrape
- **Live queries (AG-40)**: `koql/subscribe` and `koql/unsubscribe` MCP
  methods built on the kernel's durable CDC (subscribe/replay/ack). A
  subscribe answers with the current result set of a read-only MATCH
  query and streams each change as a `notifications/koql/updated` frame
  with a strictly increasing `seq`; the durable per-subscription ack
  means re-subscribing the same `sub_id` after a drop resumes without
  missing an event. Subscribing before the first evaluation closes the
  race where a commit landing mid-setup was neither backlog nor live;
  the snapshot diff absorbs replay/live boundary double-evaluations, so
  each changed result set emits exactly once (intermediate states
  coalesce into the final-state emission). Write statements are rejected
  at subscribe time.
- **Per-model vector shards (AG-23)**: `ModelAwareVectorIndex` gives
  each embedding model its own HNSW shard with its own adopted dim, so
  switching models never serves mixed-dimension results — model-scoped
  queries answer from their shard, model-less queries merge only shards
  whose dim matches the query vector, and same-dim models merge
  (dual-read during a migration). Checkpoints store a `models.json`
  manifest plus one dir per shard; pre-AG-23 single-graph checkpoints
  still load (as the legacy "" shard). The service and the Python SDK
  construct the wrapper.
- **Per-collection model bindings (AG-23b1)**: `catalog_set_type_model`
  journals a "model" catalog row per type — persisted like every catalog
  row and replaced in place; binding an undeclared type is inert, so a
  typo can never corrupt enrichment. `catalog_type_model` reads it
  fail-closed.
- **Bound models drive enrichment + migration (AG-23b2)**: the semantic
  engine passes the collection's bound model to the provider (the binding
  wins over the provider's configured default) and skips only a KO
  already on its bound model — so setting or changing a binding
  re-embeds the collection: live (the catalog row's own event triggers a
  per-type rescan) and resumably (the start catch-up re-runs the
  idempotent scan, so a kill mid-migration costs nothing). Dual-read
  during migration is the per-model shards' same-dim merge; the old
  model's vectors stay answerable until old-model queries stop.
- **Int8 scalar quantization of the vector rebuild copy (AG-20c)**: the
  in-memory rebuild copy stores int8 codes + one uniform scale per
  vector (~4x smaller than the f32 copy). The HNSW graph keeps exact
  f32, so navigation is unchanged; rebuilds dequantize for re-insert,
  and cosine is scale-invariant so the error stays bounded (guard:
  post-rebuild scores within 2e-2 of exact). Published hits are
  re-scored from the store by the kernel, so quantization error never
  reaches a published score. Checkpoint format unchanged.
- **Filtered ANN via the type index (AG-20b)**: a `VectorOnly` query
  whose filter is a lone type now scores the repo type index directly
  when the type holds at most 4096 heads — candidates scored stay
  sublinear in the object count and recall over the filtered set is
  exact (a 20/5020 split: 7580 → 20 candidates). Property-pair filters
  and larger types keep the bounded ANN pool (max(512, 16k), widened 4x
  per round). Each candidate examination is observable via
  `vector_distance_probes`.
- **Tenant accounting from KO metadata (AG-32)**: usage counters follow
  the object store — `remember`/`transact` creates and both forget modes
  update the live per-tenant count, and a rebuild buckets every head
  under its own `metadata.tenant` (tenant-less heads count as
  "default"). Before, rebuild hard-coded every object to the "default"
  tenant and the live counters never moved (every quota check read 0).
- **MCP resources, subscriptions and prompts (AG-03)**: the three spec
  resources (`aikoql://ko/{koid}`, `aikoql://conflicts/open`,
  `aikoql://session/{id}/context`) answer as text over `resources/read`
  (compiled fresh at read time); `resources/subscribe` rides the kernel
  event system and emits `notifications/resources/updated` as a hint to
  re-read; the prompts `aikoql-context` and `aikoql-review-conflicts`
  compile session context and open-conflict reviews at get time. Both
  transports share the dispatcher, so all of it serves over stdio and
  Streamable HTTP alike.

- **Structured tool output (AG-04)**: the core tools' defs carry
  `outputSchema` — real schemas for remember/get/recall, the honest
  `{"type":"object"}` for the rest — and a successful `tools/call`
  result carries `structuredContent` beside the text (errors carry
  none). Older clients ignore the extra field, newer read the
  structure; the e2e gate validates remember/get/recall results against
  their declared schemas through the official SDK.

- **MCP sampling extraction on `summarize_conversation` (AG-12b)**: with
  a client that advertises `sampling`, the server asks the client's model
  for candidate facts (`sampling/createMessage` with a fixed JSON schema
  in the prompt) and judges them with `remember_facts`'s shared judging —
  dedupe, contradiction → Conflict KO, supersede, message-range
  provenance. Any failure (no capability, unusable answer, 30 s timeout)
  degrades to the deterministic summary, whose response shape is
  unchanged.

- **MMR-diversified memory search (AG-22)**: `memory_search` reranks its
  oversampled candidates with greedy MMR before the cut — relevance
  (score normalized to the top hit) against novelty (1 − max token
  Jaccard to the already picked, λ 0.7) — so near-duplicate memories no
  longer crowd out distinct ones. Scores are never invented; the
  cross-encoder rerank stage stays open (optional, candle).
- **Memory consolidation, salience and decay (AG-13)**: every remembered
  KO is stamped with a `salience` (recency × accesses × authority ×
  links; authority is the kernel-managed rank of the origin, not caller
  settable) and `recall` refreshes it by recording access counts. A
  cadence job merges near-duplicate KOs (existing `merge`, so every
  merged KO keeps `derived_from` lineage to its sources) and demotes
  session-scoped memories past a 24 h TTL whose salience dropped below
  0.5 — demotion is an epistemic Superseded, nothing is deleted and
  `forget` stays the only deletion path (AG-13c).
- **The agent-memory benchmark harnesses (AG-61)**: `longmemeval.py` runs
  LongMemEval-S retrieval through the product path (`memory_store` /
  `memory_search` over MCP stdio, per-question subjects, session-level
  recall_any/recall_all/NDCG at k=5,10 — no LLM judge needed) and is
  fence-aware for AG-33, with `--shards/--shard` and `merge_lme_shards.py`
  to pool round-robin shards; `memory_cells.py` covers what the published
  benchmarks do not — contradiction, provenance and time travel (n=100,
  every rate 1.0, committed in `benchmarks/results/`). The full
  LongMemEval run is not yet committed (the write path costs ~1.3 s/turn
  on scalar-CPU embeddings, ~40 h single-process).

### Fixed

- **npm 11 silently dropped the bin entry (PR #26)**:
  `npm-publish/package.json` declared `bin` with a `./` prefix, which
  npm 11 auto-removed at publish — the published package had no
  executable. It is now `"run.js"`, and `npx aikoql-mcp` installs the
  wrapper again.
- **The kind failover gate's first real run exposed six bugs (AG-51)**:
  the pre-install TLS hook Job ran `openssl` + `kubectl` in
  alpine/openssl (no kubectl) — helm now renders the `repl-tls` Secret
  itself (lookup-stable CA) and the Role is lease-only; the chart arms
  `adminPasswordKey` at render (the fail-closed surface has no
  credentials without it); the non-loopback metrics+MCP bind refused
  plaintext — the pods now serve it over TLS with HTTPS probes; every
  post-initialize MCP call needs the `Mcp-Session-Id` header; a
  StatefulSet resurrects a killed pod into its own pre-restart lease
  before the standby's staleness window — the gate orphans the
  StatefulSet before the kill; and MCP sessions are process-local, so
  the gate re-initializes both sessions against the promoted leader
  (the grants and the writes are what survive). The gate now PASSes:
  the standby wins the Lease, both pre-failover writes serve, and a
  pre-kill OAuth sign-in still authorizes the new leader.

- **HTTP initialize no longer flips the stdio-only sampling flag
  (AG-12b)**: the flag is stdio process state (the sink is the stdio
  stdout); an HTTP session advertising `sampling` now deterministically
  degrades without touching it, pinned by the h019 guard test.

- **CrewAI `reset()` actually forgets**: it enumerated memories with an
  empty `find_similar` query, which pre-AG-20 zero-score padding filled
  with every visible object; the padding is gone, so reset silently
  forgot nothing. It now enumerates with `MATCH <type> RETURN *`. The
  adapter search test's "pets" query relied on the same padding and is
  replaced with one that matches ("mammals").

- **A crashed server no longer rebuilds its search indexes (AG-20d)**:
  only a replication leader checkpointed its indexes on a timer, so a
  standalone server killed or OOM-stopped rebuilt the whole HNSW on
  restart (~11 min at 1M objects). Every server now checkpoints every
  `--index-checkpoint-secs` (30 s), skipping when nothing changed.
- **Vector search uses its index at scale (AG-20)**: `find_similar`
  asked the HNSW index for every object, so a top-10 query at 1M objects
  walked the whole graph (17 s in the scale benchmark). It now asks for
  a bounded pool (512 candidates, widened only when access rules or
  filters leave fewer than k) — 11.9 ms p50 with recall@10 0.992 at 1M
  (`benches/ann_recall`).
- **`recall` and hybrid search use the indexes too (AG-20)**: `recall`
  passed its question as text, which sent vector search down the old
  full scan; RRF ranked hits with a quadratic search; and hybrid
  fusions scored every object. Hybrid now scores the union of a bounded
  vector pool and a bounded text pool — RRF at 100k: 232 ms → 7.1 ms; at
  1M: 12.7 ms p50.
- **New writes are searchable at once**: objects the index has not
  reached yet are scored exactly next to the index's candidates (up to
  10 000 unindexed events; past that, search is eventual until the index
  catches up).
- **Property indexes work under live writes (AG-21)**: one write after
  `analyze` switched every index off (stale statistics never drove a
  plan), and a lagging index cost an O(N) check per query. Indexes now
  serve their rows plus the journal tail they have not applied (up to
  10 000 events), staying exact. 100k: an indexed lookup with 100
  pending writes takes 0.25 ms instead of a 190 ms scan.
- **Range filters use indexes** (`>`, `>=`, `<`, `<=` on a
  single-property index): 0.1% range at 100k 133.6 ms → 0.15 ms.
- **Index equality matched `5` and `5.0` differently**: rows stored as
  floats were missed by `WHERE x == 5` through an index (the filter
  treats them as equal). Index keys are now order-preserving bytes with
  one numeric domain. Existing index checkpoints are rebuilt once.
- **Index builds are linear**: maintenance swept the whole index per row
  — 5 indexes over 100k objects 32.85 s → 0.26 s.
- **Journal tail reads seek** (`scan_from` in every storage engine): they
  read the whole journal before.
- **No zero-score padding**: a search hit is something the vector or
  text leg scored. Searches without an index used to pad `k` with every
  visible object at score 0, and `eval_recall` counted those pads as
  hits — recall it reported could be higher than the truth.

## [0.3.0] — 2026-10-31 (agent surface, memory as knowledge, security fixes)

### Added

- **`remember_facts` (AG-12a)**: agent-extracted facts, judged by the
  server — duplicates are not stored twice, a different value for the same
  key becomes a Conflict (never an overwrite), `supersedes` updates; each
  fact records its conversation and message range.
- **Memory scopes (AG-11)**: `memory_store`/`memory_update` take
  `scope: private | shared | session` and `remember` takes `visibility:
  private | shared`; sharing is a kernel ACL entry for every principal,
  confined to the tenant, and only the owner writes. Session memories are
  seen only from their own `run_id`. `memory_search` now waits briefly for
  the index, so a just-stored memory is found.
- **Signed audit evidence (AG-30)**: with `AIKOQL_AUDIT_SIGNING_KEY`
  (a hex Ed25519 seed file) `evidence_pack` adds `audit_signature` — a
  standard RFC 8032 signature of the audit chain, verifiable with the
  public key alone (`scripts/e2e-audit-verify.py` checks it with Python
  `cryptography`). An unusable key refuses to start.
- **One memory store (AG-10)**: the `memory_*` tools keep each memory as
  a versioned `Memory` knowledge object (recall, trace and lineage apply)
  and still write the Markdown file view; `memory_search` answers from
  the knowledge base in its old shape; an existing memory directory is
  imported once at startup.
- **`recall` (AG-02)**: one call for what is known about a question —
  semantic-led search over current knowledge (superseded generations
  excluded), each item with status, authority, a provenance line and its
  open conflicts, within `max_tokens`. Replaces `find_similar` in the
  `core` profile (`find_similar` stays, in the knowledge group).
- **Tool profiles (AG-01)**: `--tool-profile core` (or `[server]
  tool_profile`, `AIKOQL_TOOL_PROFILE`) lists 13 tools in ~6 KB instead
  of all 103 in ~43 KB — the schema every agent carries before its first
  call. The rest sit in ten groups behind the `tools_more` tool, which
  names the groups and, for one, returns its definitions and enables it
  for the session (`notifications/tools/list_changed`). Listing only:
  any tool stays callable under the caller's roles. `full` remains the
  default.

### Security

- **Dependency advisories fixed** (25 RustSec advisories in the workspace
  lockfile, 5 in the SDK fuzz crate's): `zip` 0.6 → 9.1 (critical parser
  differential; extraction outside the destination), `lopdf` 0.36 → 0.46
  (stack overflow on nested PDF objects), `rustls` → 0.23.46+ (Debug
  output exposed TLS secrets, cross-level handshake messages),
  `rustls-webpki`, `webpki-roots` (distrusted intermediates), `h2`,
  `quinn-proto`, `hickory-*`, `ctutils`, `tantivy` 0.26 → 0.27 (its `zstd`
  chain). An index written by the previous `tantivy` opens unchanged.
  Left, with the reason in `.cargo/audit.toml`: candle's `zip` 7.2.0
  extraction advisories — candle never extracts, and aikoql loads models
  only from safetensors.
- **A RustSec gate in CI** (`scripts/check-advisories.sh`, `cargo audit`
  over both lockfiles): a new advisory fails the change that brings it.
- **The audit "Ed25519" was a placeholder** that was never wired up: its
  signatures mixed bytes of the private seed into the output (one
  signature leaked the key), verification needed the private key, and
  keys were seeded from the clock. Nothing called it, so no signature was
  ever produced. It is replaced by real Ed25519 (RFC 8032, via `ring`).

### Fixed

- **`explain` and `provenance` show the evidence records** (source,
  method, location, confidence) as `evidence_records`; `explain`'s
  `evidence` list held only the object's edges.
- **A failed release version check publishes nothing.** Manual release
  runs skipped the check's result for ten publish jobs, so the first 0.3.0
  run published the Java and TypeScript SDKs while failing validation.
- **`memory_update` with only a description** no longer wipes the
  memory's body (it looked for the body after a delimiter that never
  exists).

## [0.2.4] — 2026-10-30 (remote MCP: HTTP, OAuth, TLS)

Upgrading from 0.2.3 (Docker): agent memory written by 0.2.3 lives inside
the container (`/memory`), outside the volume — copy it into the volume
before recreating: `docker exec aikoql sh -c 'mkdir -p /data/memory && cp -a
/memory/. /data/memory/'`. The database directory is renamed on the first
start of the new image; nothing else to do. Set
`-e AIKOQL_MODEL_AUTO_INSTALL=1` to have semantic search install its model.

### Added

- **TLS on every client-facing listener**: `--tls-cert/--tls-key` (or
  `AIKOQL_TLS_CERT` / `AIKOQL_TLS_KEY`) put TLS on `--listen`,
  `--native-port` and the HTTP surface (`--metrics-addr`, served as
  HTTPS). With TLS a client listener may bind any interface; without it
  plaintext stays loopback-only.
- **TLS in all five SDKs**: Rust `Client::dial_tls` / `connect_native_tls`
  with `Tls::with_ca` / `Tls::public`, Python `McpClient(tls=SSLContext)`,
  Go `WithTLS(*tls.Config)`, TypeScript `Client.dial(addr, { tls })`, Java
  `AikoqlClient.dial(addr, SSLContext)` — the server's certificate is
  verified before the token is sent; a NOT_LEADER re-dial keeps TLS.
- **MCP over Streamable HTTP**: `POST /mcp` on the HTTP surface —
  bearer-token auth (the `--tcp-token` tokens), `Mcp-Session-Id` sessions
  bound to their token, `DELETE` to end one, a loopback-only `Origin` guard
  (`AIKOQL_MCP_ALLOWED_ORIGINS` to extend it), 1 MiB bodies; HTTPS with
  `--tls-cert`. For remote MCP clients (`claude mcp add --transport http`).
  `GET /mcp` is the session's event stream (subscription events, a streamed
  query's later chunks; a newer GET supersedes; `Last-Event-ID` resumes).
- **OAuth 2.1 for MCP over HTTP** — claude.ai connectors can sign in: with
  `[auth]` logins the server is its own authorization server (RFC 9728 /
  8414 discovery from /mcp's 401, RFC 7591 registration of public clients,
  authorization code + S256 PKCE behind a login/consent page, rotating
  refresh tokens, audience-bound opaque tokens). Sign-ins persist in the
  database (SHA-256-keyed under reserved `sys/oauth/` keys: restarts,
  failovers, encryption and backups included; a removed login is revoked);
  `AIKOQL_PUBLIC_URL` sets the advertised URL behind a proxy. Verified
  against claude.ai itself (sign-in, remember/get, semantic search).
- **Client ID metadata documents (CIMD)**: an https `client_id` (Claude
  Code's) is resolved by fetching its document — public addresses only
  (checked in the resolver the connection uses), no redirects, short
  timeouts, 64 KB, cached 5 min; the document must name itself and be a
  public client. Advertised as `client_id_metadata_document_supported`.
- **`AIKOQL_MODEL_AUTO_INSTALL=1`** (or `[embedding] auto_install = true`): `serve` downloads the default embedding
  model once when it is missing (in Docker: into the `/data/models` volume);
  a failed download still serves, and `/health` says why. Off by default —
  the runtime still never downloads unasked. Model downloads honour
  `HF_ENDPOINT` and `HF_HOME`.
- **Sign-in backoff**: after five wrong passwords a login waits 1 s, then
  each failure doubles it (up to 15 min) — even the right password is
  refused meanwhile: 429 on `/api/login`, 429 + `Retry-After` on the OAuth
  sign-in page. A success resets it; unknown names are not tracked.
- **MCP protocol version negotiation**: `initialize` answers the client's
  requested version when supported (2024-11-05, 2025-03-26, 2025-06-18),
  else the newest; it used to answer 2024-11-05 to everyone. Over HTTP an
  unsupported `MCP-Protocol-Version` header is 400.
- **Docker publishes over TLS**: with a mounted certificate and
  `AIKOQL_TLS_CERT` / `AIKOQL_TLS_KEY`, the image listens on 0.0.0.0:9090
  (`-p 9090:9090` works); 9091 too when armed with
  `AIKOQL_ALLOW_REMOTE_HTTP` and a login.

### Changed

- **Breaking — remote HTTP needs TLS**: a non-loopback `--metrics-addr`
  with `allow_remote_http = true` and credentials used to serve logins and
  session tokens in plaintext; it is now refused (exit 2) unless
  `--tls-cert/--tls-key` are set. Loopback HTTP is unchanged.
- **Docker**: the database lives at `/data/aikoql` (was the redb-era name
  `/data/aikoql.redb`; a volume from an image up to 0.2.3 is renamed once,
  in place, on first start) and agent memory at `/data/memory`
  (`AIKOQL_MEMORY_DIR`; it used to live outside the volume and was lost on
  recreate).

### Fixed

- **The OAuth sign-in stayed on its page in Chrome**: the page's
  `form-action 'self'` blocked the redirect back to the client after a
  correct login; it now allows the (registered) redirect's origin.
- **Redirect URIs are screened**: a line break, space, `;` or a bad port in
  a registered redirect URI is refused (it is written into the `Location`
  header).
- **Headers split across reads**: the HTTP surface took its headers from
  one read, so a request whose headers arrived in two pieces (a slow
  client, or headers past one TCP segment) lost `Content-Length` and its
  body. It now reads to the end of the headers.
- **`aikoql model install --model-dir DIR`** without a model id ignored the
  directory and installed into `~/.aikoql/models`.

## [0.2.3] — 2026-10-17 (training data + POC hardening)

Recorded after the fact (2026-10-30) from the tag's history — 0.2.3 shipped
without a changelog section.

### Added

- **Training-data pipeline** (PR #9, `training/`): canonical schema,
  scenario generators (temporal, provenance, uncertainty, conflict,
  authorization), grounded answers with claim-level grounding, dataset
  validator and gates, synthetic multi-domain corpora with held-out
  organizations, fine-tune run + per-capability scorecard, the chat
  wrapper; `training-data.yml` workflow.
- **Query**: `CHANGESET BETWEEN` (change detection over generation
  windows), `AS_OF JOURNAL <n>`, `WHERE a OR b` returns the union, GROUP BY
  count through MCP tools; AS_OF/HISTORICAL reconstruct retraction history.
- **Studio** (POC-4 S-1..S-13): epistemic graph styling, provenance and
  timeline panels, ontology hot-reload, clearer AIKOQL1030 hints.

### Changed

- **Tenant isolation is strict**: scoped reads deny tenantless rows,
  unscoped reads are confined, empty tenants are rejected (ACCESS_DENIED);
  idempotency keys are namespaced by tenant and op kind.
- **Supersede**: atomic successor pairs at one HLC instant, successors
  inherit tenant/scope/authority and honour `valid_from`; batch supersede.
- `serve` with only `--metrics-addr` parks instead of exiting on stdin EOF.

## [0.2.2] — 2026-10-03 (Java namespace)

Recorded after the fact (2026-10-30) — 0.2.2 shipped without a changelog
section.

### Changed

- **Breaking for Java**: the Maven groupId and package moved from
  `io.aikoql` to `com.aikoql` (`com.aikoql:aikoql-client`,
  `com.aikoql.client`) — the namespace must reverse to a domain the
  project owns.

## [0.2.1] — 2026-10-03 (SDK wave + fuzz hardening)

The five-language SDK wave and the Layer B fuzz estate. No storage-format
or protocol change — a pure pin bump: the workspace, the protocol contract,
all five SDKs, the Claude Code plugin, and the npm package move in lockstep
(server and SDK refuse anything older than `0.2.1`).

### Added

- **Five first-party SDKs** (Phase D): Go, Python, Rust, TypeScript
  (all zero-dependency) and Java, sharing one cross-language conformance
  runner (16 identical vectors) and an eight-legged release-cert battery
  (`scripts/sdk-release-cert.sh`). Ships via PyPI / crates.io /
  npm / Maven Central / GitHub, release-cut automatically on tag
  (D-13..D-20).
- **SDK mutation harness** (D-17): twelve §29 mutants of the conformance
  truth, all killed by the shared runner.
- **Fuzz estate, Layer B** (F-05): seven cargo-fuzz decode boundaries over
  the real SDK wire logic (FZ-01..07), golden corpus, and a weekly
  `storage-fuzz` CI job.

### Changed

- The sfm004 pin-window flake in the storage snapshot matrix is hunted to
  a deterministic fix (F-06): the interleaved op now joins under the armed
  pin, making the pinned-segment assertion a real tooth.
- Workspace version `0.2.0` → `0.2.1` everywhere the contract touches:
  SDK `MIN_SERVER_VERSION`s, protocol `compatibility.json`, plugin,
  npm package, website and quickstart download pins.

## [0.2.0] — 2026-09-29 (launch)

The production launch: storage v2 as the default engine, hardened by the
L-11..L-27 launch milestone series (boundary matrices, proptest model
oracles, mutation-tested CI gates, a strong-claims registry, and a
per-site security disposition).

### Added

- **Storage v2 default.** The segmented LSM engine (WAL + memtable +
  segments + directory checkpoints) is the production default, ratified
  by ADR (SE2-M41, 2026-09-07). Fresh paths auto-create `aikoql-v2`;
  write-mixed 6.0× / p99 33× vs redb, RSS −30%, disk −65%, bounded
  crash recovery.
- **Durability by default.** Every ack rides an fsynced WAL frame
  (`Sync` mode); acked writes survive a hard-killed server at both the
  kernel boundary (durability suite) and the MCP boundary
  (`m_abrupt_kill_preserves_acked_writes`).
- **Background compaction** with group commit and backpressure; directory
  checkpoints (`CHECKPOINT-{gen}.log`) with fail-closed damage handling.
- **HNSW vector index** and secondary indexes (P5-M18..M21).
- **MCP server** (`aikoql-mcp serve`, stdio + TCP with fail-closed
  token auth) and the Go + Python client SDKs with a pinned minimum
  server version contract.
- **Launch hardening**: boundary/length matrices (two real product bugs
  found and fixed), proptest model oracles over every storage layer,
  a strong-claims registry pinning the estate's performance claims to
  evidence tests, and mutation-tested CI gates (ten mutation classes,
  all caught).
- `docs/SECURITY-DISPOSITION.md` — per-site disposition of the code
  scanning and Dependabot findings.

### Security

- Fixed the `lru` advisory (GHSA-rhfx-m35p-ff5j): bumped the StarRocks
  harness dev-dependency `mysql` 26 → 28 (lru 0.12.5 → 0.18.5); the
  vulnerable `IterMut` API was never called by the in-tree usage.
- Disposed all 28 code-scanning alerts (zero real findings) and
  resolved the R2-008 CodeQL threads.

### Honest boundary

Single-node; MCP-only wire; ops tooling stops at backup/restore; filtered
scan ~4.3× vs PostgreSQL (certified bound ≤8×, roadmap target ≤2×); no
conversation→knowledge ingestion loop. All post-launch, evidence-gated.

## [0.1.19] — 2026-09-07

The storage-v2 era (SE2): WAL + memtable + segmented LSM built and
certified (SE2-M1..M40), the v2 default ratified in SE2-M41, release
identity verification, and the competitor benchmark published.
