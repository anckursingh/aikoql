# SWE-bench Verified localization: AIKOQL against files-only, and what the retrospective found

25 instances (10 Django 3.2, 10 SymPy 1.1, 5 scikit-learn 0.22) from SWE-bench Verified; every repository version is one
checkout at SWE-bench's `environment_setup_commit`, indexed once with embeddings (Django 36,770 entities). The agent
(headless Claude Sonnet) gets the issue and must name the file and function the fix belongs to; the gold patch defines the
answer (functions found by parsing the base-commit file's AST). Arm A: Read/Grep/Glob. Arm B: the same plus AIKOQL with
`--tool-profile code` and the guide's rule to look up first. One run per instance per arm. Tasks: `tasks-25.json`.

## The A/B (`2026-11-20-ab-final-25x2.json`; 50 runs, 0 errors)

| | A files only | B + AIKOQL |
|---|---|---|
| right file / function | 23/25 (92%) | 20/25 (80%) |
| first-named file right | 20/25 | 17/25 |
| median tokens | 81,777 | 101,323 (+24%) |
| median turns | 6.0 | 7.0 |
| median $ per run | 0.080 | 0.093 (+16%) |

Django 10/10 vs 7/10, SymPy 9/10 vs 9/10 (B used fewer turns, 8.5 vs 10, but more tokens), scikit-learn 4/5 vs 4/5.
**AIKOQL found nothing files-only missed.** The 3-instance gap is within run-to-run noise: arm B on the same ten Django
instances scored 7/10 and then 8/10. One of A's hits (`django-13344`) was a five-file list, and the "any named file"
metric rewards that (first-file and at-most-two-files metrics are in the table). Confounds: files-only scores near its
ceiling on this set; the model has seen these public issues (answers say "going from memory"; the prompt tells both arms
to verify in the checkout, which reduces but does not remove this); arm B is *told* to look up first, which is not how a
user would deploy it; one run each.

An earlier first pass of this run was invalid: the account's usage limit ended 30 of 50 calls at once ("You've hit your
session limit") and the script scored them as misses. It now counts an errored or limit-hit call as an error, stops, and
resumes with a fingerprint check (`--redo-from`) that refuses rows from a different model, budget, prompt or index.

## Why: what the retrospective measured

1. **The agent's own lookups mostly found it.** Captured for the ten Django instances
   (`2026-11-20-django-B-with-the-agents-own-queries.json`): one short, identifier-style query per task; the gold file was
   ranked #1-#5 in 9 of 10 answers and the gold function in the top 11 for 5 of 10. Both misses had the gold file at #1/#2
   (for `django-13315` the gold function was at #2 and the agent had even put its name in the query) and then reasoned to a
   different answer. So the misses were **agent judgment after a good lookup, not a retrieval failure**.
2. **The overhead is the result itself.** A lookup puts about 2,000 tokens into the conversation and every later turn re-reads
   them: ~6 turns x 2,000 = ~12,000 of the ~20,000 extra tokens. Offline (`sweeps/budget-*.json`, title-form queries) the
   top-5 file hit is 13/25 at every budget from 400 to 2,000 tokens and the top-10 is 14-15: the extra tokens only add ranks
   11-24. Median bullets: 4 / 9 / 14 / 24 at 400 / 800 / 1,200 / 2,000.
3. **Retrieval quality depends on the query form** (`2026-11-20-offline-baseline-rank.json`, 25 tasks, no API): the title
   alone finds the gold file 22/25 (file MRR 0.47, 0.5 s); the first 700 characters of the issue 16/25 (MRR 0.22, 2.1 s); extracted
   identifiers 15/25. Function-level retrieval is weak throughout (best: 11/25 present, 5/25 in the top five).
4. **Speed** (direct timers, Django, 36,770 entities): ~85 ms re-reading the IR + ~40 ms decoding the snapshot object on every
   call; per-entity scoring is linear in the number of question words, **about 9 ms per word** (a 100-word issue 930 ms, a
   9-word title 45 ms), and facts and relations are scored per word the same way. Fingerprinting (10 ms), fusion and
   rendering are negligible. (A sampler-based guess that fingerprinting mattered was wrong; so was an epoch cache.)

## Hypotheses that were tested and failed (not shipped)

`sweeps/`: stronger rarity weighting (weight^2, weight^3) made long-issue retrieval worse (gold file present 16/25 to
12-13/25); capping scored words at 10 cut latency 3.7x (1,760 to 478 ms) but collapsed quality (16/25 to 9/25); deduplicating
words with either did no better. The relevant words in a long issue are often moderately common, and over-weighting rare
ones promotes incidental identifiers. Speed has to come from making the same scan cheaper, not from scoring less.

## Follow-up runs (same 25 instances, Sonnet, one run each)

| Arm | Gold file | Median tokens | Median $/run | Used the tool |
|---|---|---|---|---|
| A: file tools only | 23/25 | 81,777 | 0.080 | n/a |
| B: told to look up first, 2,000-token answers | 20/25 | 101,323 | 0.093 | forced |
| B: told to look up first, 800-token answers | 22/25 | 93,108 | 0.076 | forced |
| N: tool connected, neutral prompt, old description | 22/25 | 102,362 | 0.081 | 0/25 |
| N: same, new description + optional koid | 21/25 | 80,347 | 0.073 | 1/25 |

Smaller answers (800 tokens) recovered most of the gap to arm A and cost the same dollars, so they are now the documented
default. The differences in accuracy (20-23 of 25) are within run-to-run noise. When the tool is merely connected, this agent
did not reach for it (0/25, then 1/25 after a clearer description), so no benefit can be measured for that deployment: the
adoption problem is open. Speed: long-issue lookups 2,115 to 928 ms and short ones 580 to 339 ms (skipping impossible words and
caching the parsed IR), with identical ranks on all 50 offline queries.

## What this implies

On this benchmark and this agent, AIKOQL has **not** been shown to help, and costs more per run. Candidate fixes, each to be
measured offline first and confirmed once with the agent: a smaller default answer (done, see above); a
per-snapshot prefix index so scoring no longer scans every entity for every word (exact, the speed fix); caching the IR and
snapshot object per (koid, version); file-first answers; a Python context extractor for undocumented functions; and not
forcing "look up first". A fresh, untouched set (Django 4.1, SymPy 1.5, xarray, matplotlib) is the holdout for the final A/B,
because the Django set above is now tuning data.

Scripts: `benchmarks/scripts/swe_localization.py` (prep, run), `swe_offline_rank.py` (the offline inner loop).

## Agent adoption with a cheaper agent (2026-11-23, `2026-11-23-deepseek-agent-A-N.json`)

The same 25 instances with Claude Code driven by `deepseek-flash` (DeepSeek's Anthropic-compatible endpoint), arm A (files
only) and arm N (AIKOQL available, neutral prompt that says nothing about tools). Valid runs: A 15 of 25, N 20 of 25; the other
15 returned no answer (cause not diagnosed; the harness's own `--max-budget-usd 1.0`, priced at Claude rates, may have cut long runs), so these numbers are partial. Even if all 5 errored N runs had used the lookup, adoption would be 7 of 25 (28%), still under the gate. **Unprompted lookup use: 2 of 20
valid N runs (10%)**, against a gate of above 50%. On the 15 instances valid in both arms the right function was found 15/15 in
both. The reported `$` in the file uses Claude's price list, not DeepSeek's. Conclusion unchanged: no benefit from AIKOQL for
this task is shown, and none is claimed.
