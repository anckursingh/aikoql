# Retrieval tiers: what to turn on, what it costs, what was measured

AIKOQL's default is local and uses no LLM. That is the point of it: memory text never leaves the machine and ingestion needs no model API.
Everything above the default is opt-in, per feature, and each step below was kept only because a measurement supports it. The numbers are
passage recall (R@2 / R@5 / R@10) on HippoRAG's own test questions (1,000 per set) through the real server; see `docs/HIPPORAG-COMPARISON.md`.

| Tier | Settings | HotpotQA | 2Wiki | MuSiQue |
|---|---|---|---|---|
| **Default** (no LLM; CPU or GPU) | `aikoql model install`; nothing else | 71.0 / 85.9 / 95.2 | 63.5 / 74.9 / 89.5 | 43.7 / 58.4 / 68.8 |
| Reranker alone, no entity linking | `--entity-model none` | 71.0 / 85.1 / 92.2 | 63.1 / 70.4 / 73.1 | 43.2 / 57.2 / 63.8 |
| **Strong embedder, no reranker** | `--embedding-model BAAI/bge-large-en-v1.5 --rerank-model none --text-weight 0` | 73.8 / 87.3 / 96.1 | 62.4 / 75.5 / 85.4 | 41.5 / 57.4 / 69.5 |
| Small embedder, no reranker (**do not use**) | `--rerank-model none` with the default embedder | 59.5 / 79.0 / 92.8 | 52.9 / 70.1 / 80.5 | 36.8 / 52.0 / 64.7 |

A GPU build (`--features cuda` or `metal`, `--device auto`) gives the same answers as the CPU, faster.

## What each tier costs

| | Default | Strong |
|---|---|---|
| Search, Mac GPU (2Wiki, through the server) | 400 ms | 110 ms (110-143 ms across the three sets) |
| Store, Mac GPU | 59 ms | 183 ms (183-211 ms) |
| Search, CPU (20 memories of 1,800 characters) | 608 ms | 60 ms |
| Store, CPU (per memory of 1,800 characters) | 100 ms | 914 ms |
| Model files | about 424 MB | about 1.2 GB for the embedder, plus the 424 MB set |

On a GPU the strong tier searches 3.6 times faster and stores 3 times slower; on a CPU it searches 10 times faster and stores 9 times slower. It suits
memory that is read far more often than it is written. The CPU figures are from a small corpus (`benchmarks/results/hipporag-comparison/cpu-tier-costs.txt`),
the GPU figures from full corpora. On an A10G, per call: embed 2.4 ms, rerank 14.7 ms, tag 2.3 ms against 59.7, 648 and 68.1 ms on its CPU.

## Does it matter for answers? (EM / F1, 3,000 questions, one fixed reader)

| | EM | F1 |
|---|---|---|
| Closed-book (no passages) | 27.0 | 34.8 |
| BM25 top 5 | 42.6 | 51.9 |
| Reranker alone | 47.8 | 57.4 |
| **Default tier** | 48.0 | 57.9 |
| **Strong tier** | 49.2 | 59.2 |
| The gold passages (upper bound) | 68.1 | 78.6 |

Both AIKOQL tiers beat BM25 by 5.5 to 6.0 F1 points (p < 0.0001). Entity linking's recall gain does not show up in answers (default against the reranker alone
+0.5 F1, interval -0.5 to +1.4); the strong tier is +1.3 F1 over the default (interval +0.1 to +2.5, EM p = 0.08), from HotpotQA and 2Wiki, none on MuSiQue.
The reader is DeepSeek, not HippoRAG's, so compare the rows with each other, not with their paper (`benchmarks/results/hipporag-comparison/answer-accuracy.txt`).

## On agent-style text (LongMemEval-S, 120 questions, all evidence sessions in the top 5 / top 10)

Default 89.2 / 98.3, reranker alone 92.5 / 96.7, strong 90.8 / 95.0. None of the differences is significant (`longmemeval-three-tiers.txt`). On conversational
text, entity linking and the strong embedder neither help nor measurably hurt; their recall gains are on multi-hop passages.

## Which one to run

- **Default** for almost everyone: no GPU needed, average recall equal to the strong tier's (R@5 73.1 against 73.4), and entity linking lifts recall@10 by 3 to 16
  points on multi-hop questions (p < 0.0001 on all three sets).
- **Strong** when memory is read much more than it is written and a GPU (or tolerance for 0.9 s writes on a CPU) is available. It is equal on average recall,
  better on HotpotQA at every rank, worse on MuSiQue at recall@2 and on 2Wiki at recall@10 (paired tests), and a small, borderline gain in answers.
- **Never** drop the reranker while keeping the small embedder: recall@5 falls 5 to 7 points on every set (p < 0.0001).

## The settings

- `--rerank-model none|ID` and `--entity-model none|ID`: a cross-encoder re-scores the fused top 30; a tagger links memories by shared entities.
  Either can be turned off or replaced by another installed model. Entity linking works with or without the reranker.
- `--embedding-model ID`: any BERT-style sentence model, mean-pooled (MiniLM, gte) or first-token-pooled (bge); `model install` reads the pooling
  from the model's own config. Changing the embedder re-embeds memories at the next start.
- `--text-weight W` (default 1.0): how much the keyword list counts when a search fuses it with the vector list. With the small default
  embedder 1.0 is right. With a strong embedder the keyword list hurts the top ranks (bge-large on the dev split, recall@2 at weight 0 / 0.25 / 1.0:
  HotpotQA 76.9 / 73.4 / 66.7, 2Wiki 64.8 / 64.0 / 61.6, MuSiQue 44.7 / 41.8 / 39.5; 0 beats 1.0 significantly on all three and beats 0.25
  significantly on HotpotQA and MuSiQue but not on 2Wiki, paired exact tests), so 0 is best there. 0 means a memory found only by its words, with a vector far
  from the question's, is never returned; a memory with no vector yet (written a moment ago) still is. Both this weight and `--rerank-model none` also
  change `recall`, which goes through the same retrieval; that was not measured.
- `--device auto|cpu|cuda|metal`: see `docs/GPU.md` (CUDA needs a card of compute capability 8.0 or higher).
- `mmr_lambda` on a `memory_search` call (0 = pure novelty, 1 = score order): overrides the diversification. By default MMR is skipped after a rerank or a walk
  reorder, which measured the same as turning it off. Forcing 0.7 lowered recall@2 by 6.0 points on HotpotQA (p < 0.0001), 2.0 on 2Wiki (p = 0.0001) and 1.2 on MuSiQue
  (p = 0.07), and cost the strong tier 8 of 120 LongMemEval questions (p = 0.008). Its intended benefit, keeping near-duplicate memories from crowding out distinct
  ones, is not measured by any of these sets.

## What was tried and is not worth it

- **An LLM at ingestion** (entities and triples): HippoRAG's own GPT-4o-mini and Llama-3.3-70B extractions scored within 0.2 points of the local tagger on
  MuSiQue recall@5. Not built. Its value would be facts for conflict and supersede detection.
- **Triples, relations, fact-seeded walks:** no gain over entities.
- **A bigger embedder behind the reranker:** within 1 point of the default on recall@5.
- **Two walk finds instead of one:** cost HotpotQA 3 points of recall@5.

## What is not measured

Hosted embedder and reranker endpoints (not built); anything needing a 7B-class embedder; the effect of `--text-weight` and `--rerank-model none` on `recall`;
near-duplicate suppression by MMR; the CPU costs on a corpus of realistic size; Windows. HippoRAG 2's lead on 2Wiki and on average needs a stronger
model than any of these tiers use.
