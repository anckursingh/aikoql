# AIKOQL memory retrieval against BM25, dense, hybrid RAG and a graph-RAG-lite

Run 2026-11-20/21 with `benchmarks/scripts/rag_baselines.py` (baselines, ablations) and `longmemeval.py` (AIKOQL on
LongMemEval). One embedding model everywhere (all-MiniLM-L6-v2), the same input text for every system, no LLM judge, one
run. Significance is a paired exact McNemar test against hybrid retrieval on the same questions.

## What was found

`memory_search` was **vector-led**: keyword hits only filled in memories that had no embedding yet. On HotpotQA that
found both supporting paragraphs in the top 5 for **49.4%** of questions against **58.6%** for plain BM25+dense hybrid
retrieval (p < 0.001). Ablations on the same corpus (`hotpot-ablation.json`):

| AIKOQL variant | both gold in top 5 | top 10 | vs hybrid (top 5) |
|---|---|---|---|
| as it was (vector-led, MMR on) | 49.4 | 66.8 | worse, p < 0.001 |
| vector-led, MMR off | 54.0 | 68.4 | worse, p = 0.018 |
| reciprocal-rank fusion, MMR on (shipped) | 59.2 | 77.2 | level, p = 0.81 |
| fusion, MMR off | 57.0 | 77.6 | level, p = 0.33 |

The fix is fusion. MMR's effect is separate and small: with fusion, MMR on vs off is within noise (top 2: 27.6 vs 29.8,
p = 0.22; top 5: 59.2 vs 57.0, p = 0.15; top 10: 77.2 vs 77.6, p = 0.82), and with the old vector-led order MMR *hurt*
(top 2: 20.2 vs 31.8, p < 0.001). An earlier note in this directory and in commit 6fae5856 said MMR "helps" and that
switching it off "lost 5 points"; that compared two different changes and is wrong. MMR is kept for its diversity
effect, which none of these benchmarks measure.

A first fusion attempt failed the model-switch test (paraphrased questions with no
shared words): the keyword leg counted "of" and "the" and pulled the wrong memory to the top, so the keyword leg now
sees content words only. A memory with no vector yet stands in for a vector list at its text rank, so an agent still
reads its own writes.

## Final code (commit 6fae5856)

HotpotQA distractor, pooled corpus, 500 questions, 4,896 paragraphs; both gold paragraphs in the top k:

| System | all@2 | all@5 | any@5 | all@10 |
|---|---|---|---|---|
| BM25 | 24.0 | 48.4 | 95.4 | 71.6 |
| dense | 31.6 | 54.6 | 96.2 | 68.2 |
| hybrid (BM25+dense, RRF) | 28.6 | 58.6 | 98.8 | 76.4 |
| graph-lite (entity links + PPR + dense) | 17.6 | 54.6 | 96.2 | 73.8 |
| **AIKOQL memory_search** | 26.4 | **58.6** | 98.4 | **76.6** |

AIKOQL is level with hybrid (paired p = 1.0). It does not beat it.

LongMemEval-S, 120 questions (20 per type), user turns collapsed to sessions:

| System | any@5 | any@10 | all@5 | all@10 | NDCG@10 |
|---|---|---|---|---|---|
| BM25 | 92.5 | 94.2 | 83.3 | 87.5 | 83.9 |
| dense | 98.3 | 99.2 | 90.0 | 95.0 | 91.6 |
| hybrid | 97.5 | 99.2 | 89.2 | 95.0 | 91.7 |
| graph-lite | 96.7 | 99.2 | 87.5 | 95.8 | 88.9 |
| AIKOQL before the fix | 98.3 | 99.2 | 85.0 | 95.0 | 89.9 |
| AIKOQL after | 98.3 | 99.2 | 90.8 | 94.2 | 91.8 |

## A reranking stage (offline test; now in AIKOQL, see below)

The same 500 questions with the hybrid top 50 re-scored by a cross-encoder (ms-marco-MiniLM-L-6-v2), `hotpot-rerank.json`:

| System | all@2 | all@5 | any@5 | all@10 | bridge all@5 |
|---|---|---|---|---|---|
| hybrid | 28.6 | 58.6 | 98.8 | 76.4 | 50.3 |
| hybrid + cross-encoder rerank | 45.0 | **70.0** | 99.6 | **87.2** | **63.2** |

Paired against hybrid on all@5: 81 questions gained, 24 lost, p < 0.001. This is the largest lever measured; AIKOQL has no
reranking stage. The cross-encoder was trained on MS MARCO passage ranking, so a different domain (code, chat memory) must
be measured before claiming the same gain there.

## The reranking stage through AIKOQL (commit 6f732ad5)

`aikoql model install cross-encoder/ms-marco-MiniLM-L-6-v2`, then `--rerank-model` (off when not installed). Candle on CPU,
Accelerate on macOS, pool of 30, no MMR after the rerank (MMR after it cost about 10 points at top 10).

- HotpotQA (500 questions), through the server: both gold in top 5 **70.2%**, top 10 **87.2%**, median search 600 ms
  (57 ms without the reranker). Hybrid: 58.6 / 76.4. Files: `hotpot-final.json`, `hotpot-rerank.json`.
- LongMemEval-S (120 questions), same binary and harness, reranker on (`lme-aikoql-rerank.json`) against off
  (`lme-aikoql-norerank.json`); the semantic leg ran on 120/120 in both. all@5 93.3 vs 90.0, all@10 95.8 vs 94.2, ndcg@10 94.5
  vs 91.9. Paired on all@5: 5 questions gained, 1 lost, p = 0.22, so **no loss, and the gain is not significant at this
  size**. By type: multi-session 85 vs 70 all@5 and temporal ndcg@10 0.925 vs 0.860 went up; single-session-preference ndcg@10
  went down (0.781 vs 0.813), the category a web-passage cross-encoder was expected to hurt. The harness fix is not the cause
  of the gap (off-run 90.0 matches the earlier 90.8).
- A larger cross-encoder (ms-marco-MiniLM-L-12-v2, pool 30, offline, `RERANK_MODEL=` env of `rag_baselines.py`): all@5 69.0, all@10 85.8,
  against 69.6 / 85.8 for the L-6 model at the same pool. No gain (gate was +3 all@5), so L-6 stays the default.
- Entity expansion (`entity-expansion.txt`, `../../scripts/entity_expand.py`): bridge all@10 82.0 to at best 84.3, under the
  +3 gate, so it was dropped.

## Answer accuracy with a fixed reader (`qa_bench.py`, `qa-longmemeval-deepseek.json`)

Reader and judge: `deepseek-flash`, temperature 0, the same for every system; the reader gets each system's top 5 user turns with
their session dates and the question date. 120 LongMemEval-S questions, 20 per type; the semantic leg and reranker ran on all 120.
Total cost US$0.019 (off-peak rate; cap was US$5). The judge is an LLM with a simple yes/no prompt, not the benchmark's per-type judge.

| Questions | hybrid | hybrid + rerank | AIKOQL |
|---|---|---|---|
| knowledge-update (20) | 75 | 95 | 85 |
| temporal-reasoning (20) | 50 | 50 | 60 |
| multi-session (20) | 40 | 45 | 45 |
| single-session-user (20) | 75 | 70 | 80 |
| **these four (80)** | 60.0 | 65.0 | 67.5 |

Paired on the four: rerank vs hybrid 9 gained / 5 lost (p = 0.42); AIKOQL vs hybrid 8 / 2 (p = 0.11); AIKOQL vs hybrid+rerank
6 / 4 (p = 0.75). **No difference is significant.** single-session-assistant (10-20%) and single-session-preference (10%) are
excluded: the harness stores user turns only, so assistant-answer questions cannot be answered, and preference questions need the
benchmark's rubric judge, not a yes/no match. Including them, all 120: 45.0 / 46.7 / 48.3.

What it does not show: any AIKOQL-specific advantage. Its supersede and valid-time features are not used in this harness, so
this measures retrieval into answers only.

## An LLM-built graph with personalised PageRank, and node embeddings (`graph_ppr.py`, `graph-ppr-node-embeddings.txt`)

DeepSeek (`deepseek-flash`) extracted entities and relations from all 4,896 HotpotQA paragraphs (US$0.66) and the entities of each
question; graph of 31,281 entities and 73,413 edges. Seeds: the question's entities plus the reranked top 5. Baseline is the
shipped reranker (hybrid top 30 + L-6 cross-encoder). Offline experiment, **not in AIKOQL**.

| Variant | pool has both | all@5 | all@10 | bridge all@10 | paired vs baseline (all@10) |
|---|---|---|---|---|---|
| baseline | 89.4 | 69.6 | 85.8 | 82.0 | |
| PPR candidates, cross-encoder rerank | 97.4 | 71.0 | 88.4 | 85.3 | 13 gained / 0 lost, p = 0.0002 (all@5: 8 / 1, p = 0.039) |
| baseline order fused with PPR order (RRF) | 97.8 | 69.6 | **91.8** | **89.6** | 36 gained / 6 lost, p < 0.0001 |
| node embeddings (DeepWalk-style, item 8) | 93.0 | 70.2 | 86.6 | 83.0 | 4 / 0, p = 0.125 (all@5: 4 / 1, p = 0.375) |

The gate for item 7 was +3 points on bridge all@10 and it is met (+3.3 and +7.6). The gain is in ranks 6 to 10, not the top 5
(the reranked top 5 are PPR seeds, so fusion leaves them in place). **Control** (`--graph rule`, same PPR and fusion, entities by
the rule-based NER, no LLM): bridge all@10 81.7 for the fused variant against the 82.0 baseline (20 gained / 21 lost, p = 1.0),
and 83.2 for PPR candidates (p = 0.125). So the gain comes from the LLM-extracted graph, not from PPR or fusion by themselves.
Not done: the comparison with HippoRAG's published recall.
Item 8 (node embeddings) adds under +1 point and is not significant: **killed**. Limits: HotpotQA is the dataset this
approach (HippoRAG) was built for; the graph is built by an external LLM (the paragraph text leaves the machine); extraction cost
and latency per document at ingestion are not included in AIKOQL's current no-LLM ingestion path.

## Reading it, and its limits

- The HotpotQA run stored the title twice for AIKOQL (as `description` and inside the content) and once for the other
  systems; a rerun without the description (`hotpot-nodesc.json`) gives AIKOQL 58.6% = hybrid (top 10: 77.2 vs 76.4), so the
  title doubling did not inflate the result.
- After the fix AIKOQL matches hybrid retrieval and plain dense retrieval. No result here shows it ahead of them.
- The graph baseline is a cheap structural one (no LLM extraction, no community summaries), not Microsoft GraphRAG or
  HippoRAG, and it gained nothing over hybrid.
- LongMemEval at session level is nearly saturated (any@10 about 99%) and at n = 120 the 95% interval is about +/-6
  points: it cannot rank improvements. It is a regression guard here.
- `single-session-assistant` evidence sits in assistant turns, which the harness (for every system) does not store.
- Not measured: QA accuracy with a reader, the LoCoMo benchmark, supersede / temporal / contradiction handling (the
  features plain RAG lacks), and any comparison with an LLM-built graph.
