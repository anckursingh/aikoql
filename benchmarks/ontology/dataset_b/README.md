# Dataset B: financial metrics ground truth

A small, hand-checkable shop: 6 customers in three regions, 16 orders in EUR/INR/USD, 17 order
lines, 3 refunds, dated FX rates (closing and average), account balances, and a few classes that
exist only to drive refusals. Every expected answer can be checked by hand.

| File | What it holds |
|---|---|
| `data.json` | The objects, by class. Money is exact decimal text. |
| `ontology.json` | The classes, relationships, dimensions and metrics the questions run against. |
| `questions.json` | Structured questions: answerable ones, unanswerable ones with every category that applies, and ones that must end in a named typed error. |
| `expected.py` | Computes `expected.json` from `data.json` in plain Python, with no engine code. Its docstring states every rule: time zone, rate choice, rounding, nulls, semi-additive. |
| `expected.json` | The expected answers, per group, with the exact total, the row count, the tolerance and the rate rows used. |

The cases it is built to catch:
- **Midnight in another zone:** O2 (23:30 New York on Jan 31, already Feb 1 in UTC) and O6 (00:10 IST on Feb 1, still Jan 31 in New York) both belong to January and take January's rate.
- **Rate type:** an average-rate row runs alongside every closing row and must never be used by a closing metric.
- **Rounding:** three INR rows land exactly on a half (±1000.05 × 0.012010); half away from zero, half-even and half toward +∞ give three different totals.
- **Balance semantics:** `last_in_period` and `carry_forward` metrics over the same rows (February 1750 vs 11750).
- **Distinct counts:** 6 customers overall, not the 9 the per-month counts add up to.
- **Mapped but empty vs unmapped:** CreditNote answers 0; Invoice is refused.
- **Nulls:** a null amount is skipped by SUM but its order is still counted, which the AOV shows.
- **Fan trap:** `sku` is declared on revenue_usd, yet order revenue by SKU is refused (`relationship_missing`, with a message that the path fans out); line revenue by SKU is answered. An existing dimension the metric does not declare is `metric_undefined`.
- **Joins:** two N:1 hops (line to order to customer).
- **Semi-additive:** a balance takes the last value per account per month; a same-day tie is an error.
- **Per-row currency:** a missing or invalid currency code is an error. The invalid code is a markup string that must never be echoed.
- **Missing rate:** a date before the first rate row has no rate, which is an error.
- **Answerability:** concept absent, unmapped, a draft metric, ambiguous alias, missing time grain.

**Comparing results.** Every tolerance is 0. Compare values as numbers, never as strings,
because the scale of an identity (USD to USD) conversion may differ. A time grain is the
question's `time.grain`; its group key is `time`, the bucket's start date. A group with no facts
is not listed; `on_empty` applies only to a question with no grouping and no time grain.

**Scoring.** Dataset B is scored only after Codex and the advisor have each reviewed it
independently (decision D4). The files are pinned by digest in
`benchmarks/scripts/test_ontology_dataset_b.py`; any change needs a new review and a new pin.
