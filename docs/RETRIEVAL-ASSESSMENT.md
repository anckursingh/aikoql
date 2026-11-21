# AIKOQL retrieval: where it stands against RAG, hybrid RAG, GraphRAG and agentic RAG

Written 2026-11-21 from measurements in `benchmarks/results/rag-baselines/` and `benchmarks/results/swe-bench-localization/`.
Every claim below is either measured (with the file that holds the number) or marked as not measured.

## 1. Where AIKOQL stands

| | Plain RAG (dense) | Hybrid RAG (BM25 + dense) | GraphRAG / HippoRAG | Agentic RAG | AIKOQL today |
|---|---|---|---|---|---|
| Unit retrieved | text chunk | text chunk | chunk + entity graph (LLM-built) | chunks over several rounds | memory, or a code entity with relations |
| Keyword + vector fusion | no | yes | yes | yes | **yes since 6fae5856** (was vector-led) |
| Reranking stage | optional | optional | optional | usually | **none** |
| Graph used in ranking | no | no | yes (PPR / traversal / communities) | sometimes | one-hop score boost in `compile_context` only; none for memories |
| Query planning / multi-hop loop | no | no | partly | yes | none |
| Time, supersede, contradictions, provenance | no | no | no | no | **yes** (exists; unmeasured) |
| Access control on retrieval | rarely | rarely | rarely | rarely | **yes** (ACL, tenant, trust fences) |

Measured on the same data (HotpotQA pooled, 500 questions, both gold paragraphs in the top 5; LongMemEval-S, 120 questions):

- Before 6fae5856 `memory_search` was significantly **worse than hybrid** (49.4% vs 58.6%, p < 0.001). Now level with it
  (58.6% vs 58.6%, p = 1.0) and level with dense on LongMemEval (all@5 90.8 vs 90.0).
- A cross-encoder reranker on the hybrid top 50 reaches **70.0%** (top 10: 87.2%), p < 0.001. AIKOQL has no such stage.
- A cheap graph baseline (entity links + personalised PageRank) gained nothing over hybrid (54.6% vs 58.6%).
- On SWE-bench localization AIKOQL has not been shown to help an agent (`swe-bench-localization/README.md`).

**Honest position: AIKOQL is now at parity with hybrid RAG on retrieval quality and behind a reranked pipeline. It is not
ahead of any of them on any benchmark run so far.** Its claim to be better rests on features the benchmarks above do not
exercise (time, supersede, contradictions, provenance, ACL), and those are unmeasured.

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
| 1 | **Reranking stage** in `memory_search` and `compile_context`: a cross-encoder re-scores the fused top 50. A configurable model (the user's choice), off when none is installed, with the model identity recorded like the embedding model. | +11.4 points all@5, +10.8 all@10 on HotpotQA (offline) | At least +5 points on HotpotQA all@5 and no loss on LongMemEval and code-kb, through AIKOQL itself; latency budget stated |
| 2 | Move entity vectors out of the snapshot JSON into the model-aware vector index with compact binary storage | 477 MB snapshot at 36k entities | Rank-identical on code-kb and SWE offline set; snapshot size and cold-load time down at least 5x |
| 3 | Link entities across memories (wire rule-based NER and resolution into `memory_store`) and add a two-hop expansion from the entities of the top hits | Missing today (gap 1); cheap graph-lite gave 0 | At least +3 points bridge all@10 on HotpotQA, p < 0.05; otherwise drop |
| 4 | Iterative retrieval as a server option: retrieve, expand with entities from the top hits, retrieve again, fuse | Agentic-RAG feature gap | Gain on bridge questions over #3 alone |
| 5 | Measure the differentiators: LongMemEval QA accuracy with a reader on knowledge-update and temporal questions using supersede, a contradiction/staleness question set, LoCoMo | Unmeasured | Published numbers next to the papers' reported baselines, same reader model |
| 6 | Agent adoption of the code lookup (the tool was used in 1 of 25 unprompted runs) | SWE-bench arm N | Unprompted use above 50% with no accuracy loss, or stop claiming a benefit there |
| 7 | LLM-built graph (entities and relations from prose) with PPR retrieval, matched to HippoRAG's setup | The one GraphRAG-class feature with published gains | Only after #3 and #4 show the plumbing helps; compare with HippoRAG's published recall |
| 8 | Node embeddings | None | Only as the experiment in section 2, with a kill criterion |

Not claimed: that any item will help on code, chat memory or enterprise data. The reranker's gain was measured on
HotpotQA with a model trained for MS MARCO.

## 4. What to claim now

- Supportable: memory retrieval is on par with hybrid RAG (HotpotQA and LongMemEval, with paired tests); access control,
  provenance, time and supersede exist as features.
- Not supportable: "better than RAG, GraphRAG or hybrid RAG", token or dollar savings for coding agents, or any graph
  advantage.
