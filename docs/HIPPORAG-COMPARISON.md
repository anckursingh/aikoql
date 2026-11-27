# AIKOQL against HippoRAG, on HippoRAG's own questions

Measured 2026-11-24 and 2026-11-25. Data: the three multi-hop sets HippoRAG reports on (MuSiQue, 2WikiMultiHopQA, HotpotQA), the exact 1,000 questions and
passage pools its repository ships (`reproduce/dataset`: 11,656 / 6,119 / 9,811 passages). Metric: passage recall@k as HippoRAG defines it
(`src/hipporag/evaluation/retrieval_eval.py`: per question, the share of gold passages in the top k, averaged). The AIKOQL rows are the real
server (`memory_search`, 10 results), run with `benchmarks/scripts/hipporag_aikoql.py`. HippoRAG's rows are the figures in its two papers,
not rerun here. BM25 is a check on the harness: mine reproduces theirs to within about 2 points on all three sets (the largest gap is 2.0, on 2Wiki) (R@5: HotpotQA 70.9
against 72.2, 2Wiki 63.9 against 61.9, MuSiQue 40.6 against 41.2).

## Results, by what each system needs

R@2 / R@5.

| | HotpotQA | 2Wiki | MuSiQue | Average R@5 |
|---|---|---|---|---|
| **AIKOQL default tier**: CPU, no LLM, MiniLM + reranker + local entity tagger | 71.0 / 85.9 | 63.5 / 74.9 | 43.7 / 58.4 | 73.1 |
| **AIKOQL strong tier**: bge-large on a GPU, no reranker, no LLM | 73.8 / 87.3 | 62.4 / 75.5 | 41.5 / 57.4 | 73.4 |
| AIKOQL without entity linking (reranker alone) | 71.0 / 85.1 | 63.1 / 70.4 | 43.2 / 57.2 | 70.9 |
| ColBERTv2 (HippoRAG paper) | 64.7 / 79.3 | 59.2 / 68.2 | 37.9 / 49.2 | 65.6 |
| HippoRAG v1: ColBERTv2 + an LLM (GPT-3.5) extracting triples (paper) | 60.5 / 77.7 | **70.7 / 89.1** | 40.9 / 51.9 | 72.9 |
| NV-Embed-v2, a 7B embedder on a GPU (HippoRAG 2 paper) | n/a / 94.5 | n/a / 76.5 | n/a / 69.7 | 80.2 |
| HippoRAG 2: NV-Embed-v2 + a 70B model extracting triples (paper) | n/a / **96.3** | n/a / 90.4 | n/a / **74.7** | 87.1 |

- With no LLM and a CPU, AIKOQL is level with HippoRAG v1 on average recall@5 (73.1 against 72.9): ahead on HotpotQA and MuSiQue, 14 points
  behind on 2Wiki. It is about 14 points behind HippoRAG 2 on average, which spends a 7B embedder and a 70B extractor.
- Recall@10 is what a default `memory_search` returns: AIKOQL's is 95.2 / 89.5 / 68.8 (default tier). On 2Wiki the right passages are in the top
  ten far more often than in the top five.
- The strong tier is equal on average recall@5 (73.4 against 73.1) but not uniformly: paired against the default tier it is better on HotpotQA at every
  rank (p < 0.05), worse on MuSiQue at recall@2 and on 2Wiki at recall@10 (p < 0.001). It moves the cost: see `docs/RETRIEVAL-TIERS.md`.
- Not compared: HippoRAG's own answer accuracy, because it comes from a different reader (see below), and any system HippoRAG's papers do not report.
  HippoRAG's figures were measured by its authors with their models, so the rows differ in more than the method.

## Does the better retrieval become better answers?

All 1,000 questions of each set, one fixed reader (DeepSeek, top-5 passages, no chain of thought; `benchmarks/scripts/hipporag_qa.py`), EM / F1, pooled over the
three sets (3,000 questions): closed-book (no passages) 27.0 / 34.8, BM25 42.6 / 51.9, reranker alone 47.8 / 57.4, **AIKOQL default 48.0 / 57.9**,
**strong tier 49.2 / 59.2**, the gold passages 68.1 / 78.6.

- Both AIKOQL variants beat BM25 by 5.5 to 6.0 F1 points (p < 0.0001 on every set but 2Wiki, where the gain is +2.1 to +3.2, p = 0.01 to 0.04) and read
  far more than the reader already knows (closed-book is 23 points lower).
- **Entity linking does not show up in the answers:** default against the reranker alone is +0.5 F1 (95% interval -0.5 to +1.4, p = 0.66), although its
  recall@10 gain is large. The reader sees five passages, and the walk's gain is mostly at ranks 6 to 10; at recall@5 it is significant only on 2Wiki and
  MuSiQue.
- The strong tier's answers are +1.3 F1 over the default tier (interval +0.1 to +2.5, EM p = 0.08): a small, borderline gain from HotpotQA (+2.2) and 2Wiki
  (+2.3), none on MuSiQue (-0.6).
- Reading the gold passages instead of AIKOQL's top five is worth about 20 more EM points: retrieval, not the reader, is what limits multi-hop answers here.
- The reader is **not** HippoRAG's (Llama-3.3-70B with a chain of thought), so these EM/F1 cannot be set beside the QA numbers in their papers. Closed-book is a
  warning that these public sets are partly known to the reader; read the paired gaps, not the levels.
  Tables and tests: `benchmarks/results/hipporag-comparison/answer-accuracy.txt`, `paired-recall-tests.txt`.

## Agent-style text: LongMemEval-S

120 questions (the first 120 non-abstention ones of the file as downloaded 2026-11-25, sha256 `08d8dad4...`), recall of all evidence sessions in the top 5 / top 10:
default tier 89.2 / 98.3, reranker alone 92.5 / 96.7, strong tier 90.8 / 95.0. No difference is significant (entity linking against the reranker alone,
all@5: better on 2 questions, worse on 6, p = 0.29; strong against default, all@5 p = 0.75, all@10 p = 0.13). On conversational text the walk and the strong
embedder neither help nor measurably hurt. (`longmemeval-three-tiers.txt`; the first gate, `longmemeval-gate.txt`, used a version of the file that can no longer be
downloaded, so its numbers are not mixed with these.)

## What the comparison taught, including what was wrong

- **Entity linking is where the recall gain comes from.** The walk lifts recall@10 by 3 points (HotpotQA), 16 (2Wiki) and 5 (MuSiQue) over the reranker alone
  (paired, p < 0.0001 on all three); at recall@5 the gain is significant on 2Wiki (+145 questions, -24) and MuSiQue (p = 0.046) but not HotpotQA (p = 0.19).
- **The reranker is essential for the small embedder.** With MiniLM and no reranker (entity linking on) recall@5 falls to 79.0 / 52.0 / 70.1 from 85.9 / 58.4 / 74.9
  (p < 0.0001 on every set). Dropping the reranker only makes sense with a strong embedder.
- **My first placement idea was wrong.** I expected that keeping the reranker's top five fixed was costing 2Wiki recall. Four variants gave the same
  recall@5. The walk finds the right passages but the reranker, trained for single-hop relevance, ranks them 6th to 10th. Putting the walk's best find
  fourth (the reranker's top three stay) lifts 2Wiki recall@5 from 73.0 to 80.7 on a dev split (better on 124 questions, worse on 18, p < 0.0001),
  and by 3.2 points on HippoRAG's test questions; it never changed recall@2 and was neutral on the other sets. Two finds cost HotpotQA 3 points.
- **An LLM at ingestion buys nothing for retrieval here.** HippoRAG's own extraction (GPT-4o-mini: 16.3 entities per passage; Llama-3.3-70B: 12.0)
  put through AIKOQL's walk on MuSiQue scored R@5 57.9 and 57.7 against 57.7 for the local tagger (9.3 per passage), and R@10 67.5 and 69.6 against
  69.1. Relations and triples did not help either (entities only: 85.0 / 89.3 bridge recall@10 against 85.0 / 90.1 with relations), and seeding the
  walk from the facts nearest the question scored no better than seeding from the question's entities. An LLM's value would be structured facts
  for conflict detection, which is not built.
- **A better embedder barely moves the full pipeline** (bge-small, bge-base, bge-large, gte-base: within 1 point of MiniLM on recall@5 behind the
  reranker), because the reranker and the walk absorb it. Without the reranker, a strong embedder with the keyword leg turned off is competitive.
- **MMR hurts multi-hop retrieval.** Forcing the old fixed 0.7 on top of the shipped ranking lowers recall@2 by 6.0 points on HotpotQA (p < 0.0001), 2.0 on 2Wiki
  (p = 0.0001) and 1.2 on MuSiQue (p = 0.07), and the strong tier loses more; on LongMemEval-S it cost the strong tier 8 of 120 questions (p = 0.008). The server
  skips it after a rerank or a walk reorder. Its intended benefit (near-duplicate memories) is not measured by any of these sets.
- **Where AIKOQL is still behind:** 2Wiki (74.9 against 89.1 for HippoRAG v1) and, on average, HippoRAG 2. Closing that needs a stronger
  embedder than a local CPU can serve, or a scorer that understands bridge passages; neither is built.

## Caveats

- The tagger was trained on 500 HotpotQA questions' paragraphs (labelled by DeepSeek); 8.4% of HippoRAG's HotpotQA passages (86 of its 1,000
  questions) overlap. On the 914 questions with no overlap recall@5 is 85.3 against 85.4, so it does not matter. 76 of HippoRAG's HotpotQA questions
  were among those used to set the earlier walk parameters; the placement decision used a separate dev split (`benchmarks/scripts/make_dev_split.py`).
- Latencies in the first runs were measured under load or on different hardware; the like-for-like comparison (same Mac GPU, 2Wiki) is in the tiers guide: default tier 400 ms a search and 59 ms a store, strong tier 110 ms and 183 ms.
- Reproduction: every rerun on the GPU matched the earlier recall exactly except two cells that moved by 0.1 (MuSiQue reranker-alone recall@5 57.2 against 57.3 from
  a CPU run; MuSiQue strong recall@10 69.5 against 69.6), which is float noise of one question; the tables use the latest run.
- The EM/F1 reader (DeepSeek) is probably familiar with these public sets; the closed-book row measures how much.
- A passage is `title. text` for every system; HippoRAG's own pipeline formats passages differently.

## Reproduce

`benchmarks/results/hipporag-comparison/` holds the numbers behind every statement here. Scripts in `benchmarks/scripts/`: `hipporag_aikoql.py`
(through the server), `hipporag_compare.py` (the offline replica, dev-split variants), `make_dev_split.py`, `openie_to_entities.py` (HippoRAG's own
extraction as entities), `ner_dump` (an example in `aikoql-semantic`, the tagger on a corpus), `embed_sweep.py`.
