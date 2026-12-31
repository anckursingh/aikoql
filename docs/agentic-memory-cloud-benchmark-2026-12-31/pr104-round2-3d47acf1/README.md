# PR #104 round-two validation

Benchmark binary built at 3d47acf1 with the frozen benchmark harness at ee8b53a6. Codex used gpt-6.2-sol. AIKOQL and PostgreSQL ran locally with disposable synthetic data. Each model call scored 12 questions.

## Review fixes

- Current and cited MCP reads use the active run for session-scoped memory. Named writes and deletes check the same scope before touching a record. The real HTTP regression covers both read forms on two sessions of the same authenticated principal.
- Tenant and owner scope the Markdown file and index. Administrative erasure resolves the stored owner under Delete authorization and removes attributable older copies. Ambiguous files are preserved outside automatic import. Startup repairs stale generated default mirrors from the database and keeps tombstoned notes offline.
- Studio calculates the benchmark headline, table and scoped Markdown comparison from the packaged attempt manifest. The browser test changes the underlying inputs and checks that the headline changes.

## 60 held-out histories

| Context path | Strict answers | Total input | Uncached input | Median batch time |
|---|---:|---:|---:|---:|
| AIKOQL compact recall | 60/60 | 120,349 | 28,189 | 9.84 s |
| AIKOQL checkpoint | 60/60 | 114,824 | 21,640 | 9.30 s |
| PostgreSQL checkpoint | 58/60 | 114,743 | 21,559 | 11.70 s |
| PostgreSQL full-text search | 60/60 | 119,503 | 27,343 | 9.24 s |
| Scoped Markdown | 60/60 | 112,452 | 19,268 | 8.98 s |

Strict scoring requires the expected status, values and exact source IDs. Provider cache state was uncontrolled. The reported input and timings are measurements for this run.

## 12-case stress fixtures

| Scenario | AIKOQL default k=4 | PostgreSQL full-text search | Wider AIKOQL recall |
|---|---:|---:|---:|
| Exact duplicates | 11/12 | 12/12 | 12/12 at k=8 and 1,536 estimated response tokens |
| Near duplicates | 2/12 | 2/12 | 12/12 at k=12 and 3,072 estimated response tokens |

In the near-duplicate engine sweep, complete evidence rose from 0/10 to 10/10 answerable cases. Estimated retrieval output rose from 8,368 to 21,698 tokens across the 12 cases, about 2.6×. The stress tests use fixed budgets. A production adaptive policy is separate work.

## Verification

- All 95 MCP integration tests passed on this code revision. The suites covered HTTP, stdio, session scopes, named memory, recall and tool profiles.
- The local Rust server suite passed 1,163 tests with six ignored on ee1fb41e. The subsequent dispatcher change was covered by the final HTTP and other MCP integration runs.
- Claude Sonnet 5.5 Low returned quota and rate-limit errors on the provider readiness check. The Claude comparison and fresh generated bidirectional handoff remain unscored for this run. The older successful Claude held-out results are separate evidence.
- AIKOQL native decision operations passed 6/6. PostgreSQL application SQL passed 6/6.

## Warm local read adapters

| Operation | p50 | p95 |
|---|---:|---:|
| AIKOQL checkpoint | 0.492 ms | 0.611 ms |
| PostgreSQL checkpoint | 0.581 ms | 0.978 ms |
| AIKOQL compact recall | 7.567 ms | 8.863 ms |
| PostgreSQL full-text search | 1.491 ms | 1.993 ms |

These are 60 reused-connection calls per operation. PostgreSQL uses persistent psql inside Docker and includes client-side excerpt projection. AIKOQL uses native stdio. The measurements cover the local adapters.

## Raw evidence

- [Engine revision and binary hash](evidence/run.json), [held-out database arms](evidence/heldout-v1.json), [held-out Markdown](evidence/markdown-heldout.json)
- [Exact duplicates](evidence/stress-v1.json), [near duplicates](evidence/near-duplicate-v1.json), [wider exact](evidence/exact-stress-wide.json), [wider near](evidence/near-duplicate-wide.json)
- [Engine budget sweep](evidence/sweep-near-duplicate-v1.json), [lifecycle results](evidence/decision_lifecycle_comparison.json), [read timing samples](evidence/database_read_latency.json), [Claude readiness](evidence/claude-smoke.json)
