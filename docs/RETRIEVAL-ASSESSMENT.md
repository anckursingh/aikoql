# AIKOQL retrieval: where it stands against RAG, hybrid RAG, GraphRAG, agentic RAG and agent-memory systems

Scope: retrieval quality, the graph part and agent memory. Not covered: the storage engine, the query language, ingestion
performance at scale, replication and security beyond access control on retrieval.

Written 2026-11-21 from measurements in `benchmarks/results/rag-baselines/` and `benchmarks/results/swe-bench-localization/`.
Every claim below is either measured (with the file that holds the number) or marked as not measured.

## 1. Where AIKOQL stands

| | Plain RAG (dense) | Hybrid RAG (BM25 + dense) | GraphRAG / HippoRAG | Agentic RAG | Agent-memory systems (Zep/Graphiti, Mem0, Letta, LangMem) | AIKOQL today |
|---|---|---|---|---|---|---|
| Unit retrieved | text chunk | text chunk | chunk + entity graph (LLM-built) | chunks over several rounds | LLM-extracted facts / entities / graph edges | memory, or a code entity with relations |
| Keyword + vector fusion | no | yes | yes | yes | varies by system | **yes since 6fae5856** (was vector-led) |
| Reranking stage | optional | optional | optional | usually | varies | **optional cross-encoder in `memory_search`/`recall`** (not in `compile_context`) |
| Graph used in ranking | no | no | yes (PPR / traversal / communities) | sometimes | Zep/Graphiti and Mem0g: yes (graph search) | one-hop score boost in `compile_context` only; none for memories |
| Query planning / multi-hop loop | no | no | partly | yes | some | none |
| Time, supersede, contradictions, provenance | no | no | no | no | Zep/Graphiti: bi-temporal edges (`valid_at`/`invalid_at`) with LLM-driven invalidation of contradicted facts, per its paper; others vary | **yes** (exists; unmeasured) |
| Access control on retrieval | rarely | rarely | rarely | rarely | not verified | **yes** (ACL, tenant, trust fences) |

Measured on the same data (HotpotQA pooled, 500 questions, both gold paragraphs in the top 5; LongMemEval-S, 120 questions):

- Before 6fae5856 `memory_search` was significantly **worse than hybrid** (49.4% vs 58.6%, p < 0.001). Now level with it
  (58.6% vs 58.6%, p = 1.0) and level with dense on LongMemEval (all@5 90.8 vs 90.0).
- A cross-encoder reranker on the hybrid top 50 reaches **70.0%** (top 10: 87.2%), p < 0.001. Through AIKOQL (pool of 30, installed model) it gives 70.2% / 87.2% at a median 600 ms.
- A cheap graph baseline (entity links + personalised PageRank) gained nothing over hybrid (54.6% vs 58.6%).
- On SWE-bench localization AIKOQL has not been shown to help an agent (`swe-bench-localization/README.md`).

Time, supersede, contradiction handling and provenance are **not unique to AIKOQL**: Zep's Graphiti is built around a
bi-temporal graph that invalidates contradicted edges (the
[Zep paper](https://arxiv.org/html/2501.13956)). Zep, Mem0 ([paper](https://arxiv.org/html/2504.19413v1)), Letta and
LangMem are AIKOQL's direct competitors; they publish LoCoMo or LongMemEval QA numbers, with vendor-disputed methodology
(Zep contests Mem0's reported Zep scores), so those figures are not comparable to the retrieval recall here. Whether
AIKOQL's version of these features is better is unmeasured.

**Honest position: AIKOQL is at parity with hybrid RAG on retrieval quality with no model installed, and matches a reranked
pipeline on HotpotQA when the cross-encoder is installed. It is not ahead of any of them on any benchmark run so far.** Its possible edge rests on features the benchmarks above do not exercise (time, supersede,
contradictions, provenance, ACL, and local-first single-binary operation without an LLM in the ingestion path), and those
are unmeasured, and some are shared with Zep.

## 2. The graph part: what exists and what is missing

Exists: typed directed edges with ACL-checked BFS traversal and time-travel reads (`crates/engines/graph`), relations
emitted by the Rust/Python/TS code compilers, and a one-hop neighbour boost in `compile_context`
(`crates/ingestion/src/context.rs`, stale relations skipped).

Verified gaps (checked against the code on this branch):

1. **Agent memories have no graph.** `memory_store` writes `relationships: vec![]`; no entity extraction runs on the memory
   path. Rule-based NER and entity resolution exist in `ingestion` but are not wired to it.
2. **No graph signal in memory retrieval.** The only graph use in ranking is the code-context boost.
3. **No weighted or personalised traversal, shortest or multi-hop path scoring, community detection or summaries.**
   Edges carry a type only (no weight, no evidence, no valid-time on the edge in traversal scoring).
4. **No query decomposition and no iterative retrieve-reflect loop.** Every call is one shot.
5. **Entity vectors are a JSON property on the snapshot object, scored by brute force**, not rows in the vector index
   (the Django snapshot embeds to 477 MB; scaling risk above about 100k entities).
6. **No LLM-based extraction** of entities and relations from prose, which is what GraphRAG and HippoRAG build on.

Node embeddings (Node2Vec / GraphSAGE) are a gated experiment, not a priority: the cheap structural baseline gained
nothing, memories have no edges to learn from, and the published graph-RAG gains come from query-time traversal over an
extracted graph.

## 3. Improvement plan, ordered by measured effect

Each row is one claim, the benchmark that tests it, and the gate that decides whether it ships. Run with the same
protocol as `rag_baselines.py` (same input to every system, paired McNemar against hybrid, one fixed seed).

| # | Change | Evidence | Gate to ship |
|---|---|---|---|
| 1 | **Reranking stage** in `memory_search` and `compile_context`: a cross-encoder re-scores the fused top 30 (the shipped pool; 50 was not faster to reach the same result). A configurable model (the user's choice), off when none is installed, with the model identity recorded like the embedding model. Run the reranker before MMR and map its scores into (0, 1] (sigmoid or rank-based): `mmr_rerank` divides by the top score, and negative cross-encoder logits would turn MMR into a pure novelty ordering. | +11.4 points all@5, +10.8 all@10 on HotpotQA (offline). **Result: shipped for `memory_search`/`recall` only** (`compile_context` is not reranked and the code-kb gate was not run; the model is web-passage trained). HotpotQA 70.2 / 87.2 at 600 ms; LongMemEval 93.3 vs 90.0 all@5 with/without (p = 0.22, no loss) | At least +5 points on HotpotQA all@5 and no loss on LongMemEval and code-kb, through AIKOQL itself; p50 latency for 50 pairs on CPU stated and within the existing 339-928 ms lookup budget |
| 2 | Move entity vectors out of the snapshot JSON into the model-aware vector index with compact binary storage | 477 MB snapshot at 36k entities | Rank-identical on code-kb and SWE offline set; snapshot size and cold-load time down at least 5x. **Result: gate partly met, shipped as half-precision binary in the snapshot** (`entity_embeddings_f16`, old JSON still read). The vector property is 5x+ smaller (unit-tested); a whole `crates/ingestion` index went from 33.7 MB to 14.8 MB (2.3x, the IR JSON is unchanged); 15 of 15 compile_context answers byte-identical to the old format. Cold load was not measurable at that size (0.06 s vs 0.04 s); the SWE-scale case (477 MB Django snapshot) was not re-run. Not moved into the HNSW index: no query-time gain was shown. |
| 3 | Link entities across memories (wire rule-based NER and resolution into `memory_store`) and add a two-hop expansion from the entities of the top hits | Missing today (gap 1); cheap graph-lite gave 0 | At least +3 points bridge all@10 on HotpotQA, p < 0.05; otherwise drop. **Result: dropped** (before the LLM-graph result below: the method was entity-sharing expansion, not PPR). Offline, expanding the reranked top 30 with the paragraphs that share an entity with the top 3 or 5 hits gave bridge all@10 82.0 → 83.8 / 83.2 / 84.3 (best +2.3, under the +3 gate); `benchmarks/results/rag-baselines/entity-expansion.txt`, `benchmarks/scripts/entity_expand.py`. Not built into `memory_store`. |
| 4 | Iterative retrieval as a server option: retrieve, expand with entities from the top hits, retrieve again, fuse | Agentic-RAG feature gap | Gain on bridge questions over #3 alone. **Not started.** #3 gave no gain, but the pool-has-both rate rose from 89% to 97% with the LLM graph (#7), so this is live again if #7 is built. |
| 5 | Measure the differentiators: LongMemEval QA accuracy with a reader on knowledge-update and temporal questions using supersede, a contradiction/staleness question set, LoCoMo | Unmeasured | Head-to-head with Zep, Mem0 and Letta on the same questions and reader model (their published numbers are disputed and not comparable); this is the real competitive test |
| 6 | Agent adoption of the code lookup (the tool was used in 1 of 25 unprompted runs) | SWE-bench arm N | Unprompted use above 50% with no accuracy loss, or stop claiming a benefit there. **Result: gate failed.** 2 of 20 valid runs used the lookup with a DeepSeek agent (10%); accuracy equal; 15 of 50 runs gave no answer. No benefit is claimed. |
| 7 | LLM-built graph (entities and relations from prose) with PPR retrieval, matched to HippoRAG's setup | The one GraphRAG-class feature with published gains | Only after #3 and #4 show the plumbing helps; compare with HippoRAG's published recall. **Result: gate met offline** (the precondition was not, and was run anyway): LLM-extracted graph + PPR gives bridge all@10 82.0 to 85.3 (p = 0.0002), 89.6 fused with the reranked order (p < 0.0001); all@5 +0 to +1.4. The rule-NER control gave no gain (bridge all@10 81.7 fused), so the gain needs the LLM-built graph. Not built into AIKOQL: it needs an external LLM at ingestion (memory text leaves the machine, cost and latency per document), a product decision. HippoRAG's published recall was not compared |
| 8 | Node embeddings | None | Only as the experiment in section 2, with a kill criterion. **Result: killed.** Added +0.6 all@5 and +0.8 all@10 (p = 0.37 / 0.125) on the LLM graph |

Not claimed: that any item will help on code, chat memory or enterprise data. The reranker's gain was measured on
HotpotQA with a model trained for MS MARCO.

## 4. What to claim now

- Supportable: memory retrieval is on par with hybrid RAG without a reranker and +11 points on HotpotQA with one (paired test, p < 0.001); no loss on LongMemEval; access control,
  provenance, time and supersede exist as features (Zep has bi-temporal invalidation too; AIKOQL's differences are local,
  single-binary operation and no LLM in the ingestion path, not the existence of the feature).
- MMR's effect on these benchmarks is within noise under fusion; it is kept for diversity, which is not measured here.
- Not supportable: "better than RAG, GraphRAG or hybrid RAG", token or dollar savings for coding agents, or any graph
  advantage.

## 5. Found along the way

- With an embedding model installed, the Studio Ask panel does not refuse an unknowable question: its fallback keeps every vector
  neighbour (`h.score > 0.0` in `chat/context.rs`, from CHAT-HYBRID, already on main), so it answers from the nearest facts. The studio
  e2e now runs with no model installed so it tests the refusal path; the model-installed behaviour is a separate bug, not fixed here.
- Codex review of the branch (P2, `tools/query.rs`, the `pending` list): an unembedded memory is voted into the fusion by both the
  text list and the `pending` list. Left as is, on purpose: an embedded memory normally appears in the vector list and the text
  list, so `pending` gives a memory with no vector yet the same two votes (at its text rank) instead of one; without it a memory
  written a moment ago is crowded out. It applies only while embeddings are being built, and every benchmark here waited for
  them (`wait_idle`), so none of the measured numbers depend on it.
