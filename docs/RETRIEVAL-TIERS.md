# Retrieval tiers: what to turn on, what it costs, what was measured

AIKOQL's default is local and uses no LLM. That is the point of it: memory text never leaves the machine and ingestion needs no model API.
Everything above the default is opt-in, per feature, and each step below was kept only because a measurement supports it. The numbers are
passage recall (R@2 / R@5 / R@10) on HippoRAG's own test questions through the real server; see `docs/HIPPORAG-COMPARISON.md`.

| Tier | Settings | HotpotQA | 2Wiki | MuSiQue | Cost |
|---|---|---|---|---|---|
| **Default** (CPU, no LLM) | `aikoql model install`; nothing else | 71.0 / 85.9 / 95.2 | 63.5 / 74.9 / 89.5 | 43.7 / 58.4 / 68.8 | a search about 0.6-1 s on a CPU; a store about 60 ms |
| Reranker alone, no entity linking | `--entity-model none` | 71.0 / 85.1 / 92.2 | 63.1 / 70.4 / 73.1 | 43.2 / 57.3 / 63.8 | a store about 26 ms faster |
| **GPU** (same answers, faster) | a build with `--features cuda` or `metal`; `--device auto` | same | same (63.5 / 74.9 / 89.5, identical to the CPU run) | same | 2Wiki through the server on a Mac GPU: search 400 ms against 942 ms on a loaded CPU, store 59 ms. Per call on an A10G: embed 2.4 ms, rerank 14.7 ms, tag 2.3 ms against 59.7, 648, 68.1 ms on its CPU |
| **Strong embedder, no reranker** | `--embedding-model BAAI/bge-large-en-v1.5 --rerank-model none --text-weight 0` on a GPU build | 73.8 / 87.3 / 96.1 | 62.4 / 75.5 / 85.4 | 41.5 / 57.4 / 69.6 | on the same Mac GPU: search 110-143 ms (default tier 400 ms), a store 183-211 ms (default tier 59 ms); 1.2 GB model |

How to read it: the strong tier has the same recall as the default on average (R@5 73.4 against 73.1); it is a latency and cost trade. On the same GPU its searches
are 3.6 times faster (110 ms against 400 ms on 2Wiki) and its writes about 3 times slower (183 ms against 59 ms). That suits memory that is read far more often than it is written. The GPU row changes speed, not results (the bench checks that: `aikoql model bench --device cuda`).

## The settings

- `--rerank-model none|ID` and `--entity-model none|ID`: a cross-encoder re-scores the fused top 30; a tagger links memories by shared entities.
  Either can be turned off or replaced by another installed model. Entity linking works with or without the reranker. With the default MiniLM,
  no reranker and the entity walk is better than no reranker alone (dev split, paired: recall@5 67.5 to 77.2 on 2Wiki and 49.4 to 53.9 on MuSiQue,
  recall@10 better on all three, recall@2 not significantly different; the offline harness has no MMR, which the plain no-reranker path applies).
- `--embedding-model ID`: any BERT-style sentence model, mean-pooled (MiniLM, gte) or first-token-pooled (bge); `model install` reads the pooling
  from the model's own config. Changing the embedder re-embeds memories at the next start.
- `--text-weight W` (default 1.0): how much the keyword list counts when a search fuses it with the vector list. With the small default
  embedder 1.0 is right. With a strong embedder the keyword list hurts the top ranks (bge-large on the dev split, recall@2 at weight 0 / 0.25 / 1.0:
  HotpotQA 76.9 / 73.4 / 66.7, 2Wiki 64.8 / 64.0 / 61.6, MuSiQue 44.7 / 41.8 / 39.5; 0 beats 1.0 significantly on all three and beats 0.25
  significantly on HotpotQA and MuSiQue but not on 2Wiki, paired exact tests), so 0 is best there. Both this weight and `--rerank-model none`
  also change `recall`, which goes through the same retrieval; that was not measured. 0 means a memory found only by its words, with a vector far from the question's, is
  never returned; a memory with no vector yet (written a moment ago) still is.
- `--device auto|cpu|cuda|metal`: see `docs/GPU.md` (CUDA needs a card of compute capability 8.0 or higher).

- `mmr_lambda` on a `memory_search` call (0 = pure novelty, 1 = score order): overrides the diversification. By default MMR is skipped after a rerank or a walk
  reorder, which measured the same as turning it off; forcing 0.7 cost 2.0 to 2.7 points of 2Wiki recall@2 and 0.3 cost 7.5 to 9.4 (one dataset, no paired test; `benchmarks/results/hipporag-comparison/mmr-on-off-2wiki.txt`).
  Its benefit (near-duplicate memories) is not measured here.

## What was tried and is not worth it

- **An LLM at ingestion** (entities and triples): HippoRAG's own GPT-4o-mini and Llama-3.3-70B extractions scored within 0.2 points of the local tagger on
  MuSiQue recall@5. Not built. Its value would be facts for conflict and supersede detection.
- **Triples, relations, fact-seeded walks:** no gain over entities.
- **A bigger embedder behind the reranker:** within 1 point of the default on recall@5.
- **Two walk finds instead of one:** cost HotpotQA 3 points of recall@5.

## What is not measured

The strong tier on LongMemEval or agent-style text, and on a CPU (bge-large on a CPU is slow to index); hosted embedder and reranker endpoints (not built);
anything needing a 7B-class embedder; Windows. HippoRAG 2's lead on 2Wiki and on average needs a stronger model than any of these tiers use.
