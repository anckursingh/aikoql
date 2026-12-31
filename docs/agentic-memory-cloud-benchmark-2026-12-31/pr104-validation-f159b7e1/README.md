# PR #104 memory validation

Tested [PR #104 at f159b7e1](https://github.com/anckursingh/aikoql/pull/104/commits/f159b7e1bd13ddd11f5c31badf327050565e7654) using the benchmark harness at ee8b53a. AIKOQL and PostgreSQL 16 ran locally against disposable synthetic data. Codex CLI 0.167.0 called gpt-6.2-sol. Antigravity CLI 1.6.7 first called Gemini Neon Low, then ran a separate comparison using Claude Sonnet 5.5 Low. Each held-out model call covered 12 questions. No deployment was performed.

## Regression tests

| Check | Result |
|---|---:|
| Rust server suite | 1,162 passed, 6 ignored |
| MCP memory scopes, recall and discovery | 24 passed |
| MCP stdio protocol | 29 passed |
| Studio browser smoke and benchmark manifest reconciliation | Passed |
| PostgreSQL exact checkpoint, TTL and concurrent writers | Passed |
| AIKOQL native decision lifecycle | 6/6 |
| PostgreSQL application SQL decision lifecycle | 6/6 |

The lifecycle checks cover the current successor, historical approval, two-source lineage, unresolved conflicts, dependency invalidation and retraction. AIKOQL handled these using native operations. The PostgreSQL control implemented the lifecycle in application SQL.

## Held-out accuracy

The same 60 frozen histories cover superseded decisions, point-in-time questions, two-source handoffs, unresolved conflicts, abstention and stale revisions. Strict scoring requires the correct status, values and exact source IDs. All Codex and Claude batches in this table completed.

| Context path | Codex | Antigravity with Claude |
|---|---:|---:|
| AIKOQL compact recall | 60/60 | 60/60 |
| AIKOQL checkpoint | 60/60 | 52/60 |
| PostgreSQL checkpoint | 60/60 | 52/60 |
| PostgreSQL full-text search | 60/60 | 50/60 |
| Scoped Markdown | 60/60 | 50/60 |


Every Claude miss in the held-out comparison was a historical “as of” question. Compact recall resolved all 10. Either exact checkpoint resolved 2/10, while Markdown and PostgreSQL search resolved 0/10. In the Markdown control, Claude cited the newer approval instead of the approval effective on the date asked. The retrieval paths used text search. Native temporal operations were tested separately in the lifecycle suite.

## Input and elapsed time on the held-out set

| Context path | Codex total input | Codex uncached input | Codex median batch | Claude reported input | Claude cache reads | Claude median batch |
|---|---:|---:|---:|---:|---:|---:|
| AIKOQL compact recall | 122,274 | 27,554 | 8.69 s | 144,789 | 57,105 | 7.20 s |
| AIKOQL checkpoint | 115,198 | 21,502 | 8.86 s | 137,252 | 57,105 | 7.31 s |
| PostgreSQL checkpoint | 115,629 | 21,421 | 9.31 s | 137,216 | 57,105 | 7.42 s |
| PostgreSQL full-text search | 121,554 | 26,834 | 9.18 s | 144,012 | 57,105 | 7.49 s |
| Scoped Markdown | 112,883 | 19,187 | 8.69 s | 134,374 | 57,105 | 7.91 s |


Scoped Markdown had the lowest Codex uncached input and tied every other path on accuracy. With Claude, compact recall used 7.8% more reported input than scoped Markdown and answered 10 more questions correctly. Reported input per strict correct answer was about 2,413 for compact recall and 2,687 for Markdown, about 10% lower for the recall arm. The Claude usage and cache counters are shown as reported by Antigravity. Provider cache state was uncontrolled, so these are run measurements rather than a price forecast.

## Retrieval under distractor pressure

Default compact AIKOQL recall used k=4 and a 768-token estimated inner response cap. The same 12 questions were run with exact duplicates and small metadata variations. The PostgreSQL comparator used scoped lexical retrieval with exact-body diversification.

| Stress set and context path | Codex | Antigravity with Claude |
|---|---:|---:|
| Exact duplicates, AIKOQL checkpoint | 12/12 | 12/12 |
| Exact duplicates, PostgreSQL checkpoint | 12/12 | 12/12 |
| Exact duplicates, AIKOQL compact recall | 10/12 | 0/12 (no parseable answer batch) |
| Exact duplicates, PostgreSQL full-text search | 12/12 | 12/12 |
| Near duplicates, AIKOQL checkpoint | 12/12 | Unscored (1 provider error) |
| Near duplicates, PostgreSQL checkpoint | 12/12 | Unscored (1 provider error) |
| Near duplicates, AIKOQL compact recall | 2/12 | Unscored (1 provider error) |
| Near duplicates, PostgreSQL full-text search | 2/12 | Unscored (1 provider error) |
| Exact duplicates, AIKOQL k=8 and 1,536 | 12/12 | 12/12 |
| Near duplicates, AIKOQL k=12 and 3,072 | 12/12 | 12/12 |


In eight independent, freshly seeded exact-duplicate runs, first-pass compact recall at k=4 returned complete sources for 8/10 answerable cases every time. The same two older approvals were missing before the model ran. At k=8 and 1,536 tokens, 8/8 runs found every required source. The ordered engine sweep showed better default coverage than those independent first-pass runs. The first-pass result matches the two errors in the Codex answer run.

On near-duplicates, both default search paths answered only the two abstentions correctly in Codex. The AIKOQL budget sweep found complete sources and values on 0/10 answerable cases at default and 10/10 at k=12. Estimated engine output rose from 8,368 to 21,698 tokens across the 12 questions, about 2.6×. Both clients scored 12/12 with the wider AIKOQL prompt. Claude had also hit its provider quota on the default near-duplicate prompts and on the isolated default retries.

Claude's original exact-duplicate compact run returned a provider response with usage but yielded no parseable answer batch, so it scored 0/12. Its isolated default retry hit quota. That format failure is separate from the two evidence omissions measured in the independent engine runs.

## Warm local reads

60 reused-connection calls per operation. PostgreSQL uses persistent psql inside Docker and includes client-side excerpt projection. AIKOQL uses native stdio. These measurements cover the local adapters.

| Operation | p50 | p95 |
|---|---:|---:|
| AIKOQL checkpoint | 0.484 ms | 0.719 ms |
| PostgreSQL checkpoint | 0.607 ms | 1.075 ms |
| AIKOQL compact recall | 7.619 ms | 9.164 ms |
| PostgreSQL full-text search | 1.596 ms | 2.206 ms |


## Handoffs, Cloud and CI

- The fresh bidirectional generated handoff could not complete. On Claude, the reader returned no scored results for the Codex-written handoff with any of the three stores. The Antigravity writer then produced no valid checkpoint for the reverse direction. Both Gemini attempts had the same completion blocker. The separate checkpoint tests verified payload readback after restart and the PostgreSQL stale-write race. The previously recorded cross-agent success used an older build.
- The deployed, isolated Cloud pilot passed an authenticated read-only search for a known synthetic fixture. Its advertised tools lacked the reviewed compact format and exact-version read arguments. The PR validation used a local build and made no Cloud writes.
- Gemini completed 7/20 held-out database batches and 2/5 held-out Markdown batches on the first attempt. All scored answers in those batches passed. The other requests reported quota and rate-limit errors. Gemini results are separate from Claude results and are not used in the comparative table.
- At the CI snapshot, 3 in progress, 26 success. [GitHub Actions](https://github.com/anckursingh/aikoql/actions/runs/53018502768)

## What to fix next

1. Prioritize eligible historical approvals in first-pass retrieval. Two known sources consistently missed the four-item result even with exact-body diversification.
2. Add a bounded fallback when retrieved evidence is incomplete. The wider configurations recover the stress cases, with a measurable context cost. Preserve checkpoints for known resumable state.
3. Add a controlled repeat with fresh and warmed prefixes, a larger representative corpus, single-task billing and generated handoffs in both directions. The current benchmark supplies project labels and uses synthetic histories. It does not measure large-corpus scaling or automatic handoff during ordinary desktop use.

## Raw evidence

- [Codex and Gemini held-out database arms](evidence/heldout-v1.json), [Codex and Gemini Markdown](evidence/markdown-heldout.json), [Claude database arms](evidence/claude-heldout-v1.json), [Claude Markdown](evidence/claude-markdown-heldout.json)
- [Exact-duplicate independent repetitions](evidence/exact-stress-repeat.json), [near-duplicate budget sweep](evidence/sweep-near-duplicate-v1.json), [lifecycle results](evidence/lifecycle.json), [latency samples](evidence/read-latency.json)
- [Claude stress](evidence/claude-stress-v1.json), [Claude near-duplicates](evidence/claude-near-duplicate-v1.json), [Claude wider exact](evidence/claude-exact-stress-wide.json), [Claude wider near](evidence/claude-near-duplicate-wide.json)
- [Cloud read smoke](evidence/cloud-read-smoke.json) and [PR CI snapshot](evidence/ci.json)
