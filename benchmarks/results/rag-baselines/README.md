# AIKOQL memory retrieval against BM25, dense, hybrid RAG and a graph-RAG-lite

Run 2026-11-20 with `benchmarks/scripts/rag_baselines.py` (baselines) and `longmemeval.py` (AIKOQL on LongMemEval).
Same embedding model everywhere (all-MiniLM-L6-v2). No LLM judge. One run, no confidence intervals.

## HotpotQA distractor, pooled corpus (500 questions, 4,896 paragraphs; both gold paragraphs in the top k)

| System | all@2 | all@5 | any@5 | all@10 |
|---|---|---|---|---|
| BM25 | 17.0 | 39.8 | 91.4 | 67.0 |
| dense | 29.2 | 53.4 | 95.6 | 68.4 |
| hybrid (BM25+dense, RRF) | 25.0 | 54.2 | 97.8 | 75.0 |
| graph-lite (entity links + PPR + dense) | 18.0 | 53.6 | 95.6 | 73.4 |
| AIKOQL memory_search | 19.6 | 50.4 | 95.2 | 66.0 |

## LongMemEval-S, 120 questions (20 per type), user turns collapsed to sessions

| System | any@5 | any@10 | all@5 | all@10 | NDCG@10 |
|---|---|---|---|---|---|
| BM25 | 92.5 | 94.2 | 83.3 | 87.5 | 83.9 |
| dense | 98.3 | 99.2 | 90.0 | 95.0 | 91.6 |
| hybrid | 97.5 | 99.2 | 89.2 | 95.0 | 91.7 |
| graph-lite | 96.7 | 99.2 | 87.5 | 95.8 | 88.9 |
| AIKOQL | 98.3 | 99.2 | 85.0 | 95.0 | 89.9 |

## Reading it

AIKOQL is level with dense retrieval and a little behind hybrid on multi-hop (HotpotQA all@10 66.0 vs 75.0); on
LongMemEval every embedding system is within noise of the others (n=120: about +/-3 points) and the benchmark is nearly
saturated at any@10. `memory_search` is dense-led (keyword hits only fill in memories that have no embedding yet) and
applies MMR diversification, which costs recall when a question needs two specific paragraphs. The graph baseline is a
cheap structural one (no LLM extraction, no community summaries), not Microsoft GraphRAG or HippoRAG.
No result here shows AIKOQL ahead of plain hybrid RAG. `single-session-assistant` evidence sits in assistant turns,
which the harness (for every system) does not store; it still scores because the user turns repeat the topic.
