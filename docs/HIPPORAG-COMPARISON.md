# AIKOQL against HippoRAG, on HippoRAG's own questions

Measured 2026-11-24. Data: the three multi-hop sets HippoRAG reports on (MuSiQue, 2WikiMultiHopQA, HotpotQA), the exact 1,000 questions and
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
| AIKOQL without entity linking (reranker alone) | 71.0 / 85.1 | 63.1 / 70.4 | 43.2 / 57.3 | 70.9 |
| ColBERTv2 (HippoRAG paper) | 64.7 / 79.3 | 59.2 / 68.2 | 37.9 / 49.2 | 65.6 |
| HippoRAG v1: ColBERTv2 + an LLM (GPT-3.5) extracting triples (paper) | 60.5 / 77.7 | **70.7 / 89.1** | 40.9 / 51.9 | 72.9 |
| NV-Embed-v2, a 7B embedder on a GPU (HippoRAG 2 paper) | n/a / 94.5 | n/a / 76.5 | n/a / 69.7 | 80.2 |
| HippoRAG 2: NV-Embed-v2 + a 70B model extracting triples (paper) | n/a / **96.3** | n/a / 90.4 | n/a / **74.7** | 87.1 |

- With no LLM and a CPU, AIKOQL is level with HippoRAG v1 on average recall@5 (73.1 against 72.9): ahead on HotpotQA and MuSiQue, 14 points
  behind on 2Wiki. It is about 14 points behind HippoRAG 2 on average, which spends a 7B embedder and a 70B extractor.
- Recall@10 is what a default `memory_search` returns: AIKOQL's is 95.2 / 89.5 / 68.8 (default tier). On 2Wiki the right passages are in the top
  ten far more often than in the top five.
- The strong tier is not an upgrade on recall (73.4 against 73.1 average recall@5; behind at the top ranks on MuSiQue and 2Wiki, ahead on HotpotQA).
  It moves the cost: see `docs/RETRIEVAL-TIERS.md`.
- Not compared: answer accuracy (EM/F1; it needs a reader model), and any system HippoRAG's papers do not report. HippoRAG's figures were measured by
  its authors with their models, so the rows differ in more than the method.

## What the comparison taught, including what was wrong

- **Entity linking is where the gain comes from.** The walk lifts recall@10 by 3 points (HotpotQA), 16 (2Wiki) and 5 (MuSiQue) over the reranker alone.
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
- **Where AIKOQL is still behind:** 2Wiki (74.9 against 89.1 for HippoRAG v1) and, on average, HippoRAG 2. Closing that needs a stronger
  embedder than a local CPU can serve, or a scorer that understands bridge passages; neither is built.

## Caveats

- The tagger was trained on 500 HotpotQA questions' paragraphs (labelled by DeepSeek); 8.4% of HippoRAG's HotpotQA passages (86 of its 1,000
  questions) overlap. On the 914 questions with no overlap recall@5 is 85.3 against 85.4, so it does not matter. 76 of HippoRAG's HotpotQA questions
  were among those used to set the earlier walk parameters; the placement decision used a separate dev split (`benchmarks/scripts/make_dev_split.py`).
- Latencies in the first runs were measured under load or on different hardware; the like-for-like comparison (same Mac GPU, 2Wiki) is in the tiers guide: default tier 400 ms a search and 59 ms a store, strong tier 110 ms and 183 ms.
- A passage is `title. text` for every system; HippoRAG's own pipeline formats passages differently.

## Reproduce

`benchmarks/results/hipporag-comparison/` holds the numbers behind every statement here. Scripts in `benchmarks/scripts/`: `hipporag_aikoql.py`
(through the server), `hipporag_compare.py` (the offline replica, dev-split variants), `make_dev_split.py`, `openie_to_entities.py` (HippoRAG's own
extraction as entities), `ner_dump` (an example in `aikoql-semantic`, the tagger on a corpus), `embed_sweep.py`.
