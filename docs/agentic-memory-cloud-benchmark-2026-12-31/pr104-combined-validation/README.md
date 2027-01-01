# PR #104 combined validation

This report consolidates memory isolation, recovery, recall, and handoff evidence on PR #104. The scored follow-up binary was built at `44cfc577`. The selection guard at `7bbff4c4` preserved all required source sets in a retrieval-only rerun. [Follow-up benchmark and raw results](../pr104-recall-follow-up-44cfc577/README.md)

## Answer quality and reader input

| Configuration | Held-out | Exact duplicates | Near-duplicates | Held-out uncached Codex input |
|---|---:|---:|---:|---:|
| AIKOQL native handoff | 60/60 | 12/12 | 12/12 | 19,823 |
| AIKOQL ranked compact | 60/60 | 12/12 | 12/12 | 28,001 |
| AIKOQL baseline compact, matched rerun | 60/60 | 11/12 | 2/12 | 27,764 |
| AIKOQL full selected sources, earlier run | 60/60 | 10/12 then 11/12 | 2/12 | 17,706 |
| AIKOQL checkpoint, earlier run | 60/60 | — | — | 21,640 |
| PostgreSQL full-text search, earlier run | 60/60 | 12/12 | 2/12 | 27,343 |
| PostgreSQL checkpoint, earlier run | 58/60 | — | — | 21,559 |
| Scoped Markdown, earlier run | 60/60 | — | — | 19,268 |
| Mem0 OSS vector search, earlier run | 60/60 | 4/12 | 4/12 | 17,741 |
| Graphiti episode search, earlier run | 60/60 | 2/12 | 2/12 | 17,784 |

Native handoff used 28.6% fewer uncached tokens than baseline compact in the matched AIKOQL run. Near-duplicate required-source coverage rose from 0/10 to 10/10 and stale answers fell from two to zero. Earlier full-source, Markdown, Mem0, and Graphiti runs used fewer held-out uncached reader input tokens than native handoff. The peer token counts came from separate runs with uncontrolled provider cache state. [AIKOQL follow-up](../pr104-recall-follow-up-44cfc577/README.md), [peer comparison](../pr104-peer-comparison-3d47acf1/README.md), [PostgreSQL and Markdown](../pr104-round2-3d47acf1/README.md)

Strict answers require matching status, values, and source IDs. The frozen workload consists of 60 synthetic workstreams and two 12-case stress variants. The scored follow-up requested four sources with a 768-token estimated server budget. The fixtures were available during development. A dash indicates a configuration had no recorded score for that fixture.

The earlier warm local adapter probe measured AIKOQL and PostgreSQL checkpoint medians of 0.492 ms and 0.581 ms, respectively. It measured compact AIKOQL recall at 7.567 ms and PostgreSQL full-text search at 1.491 ms. Those measurements cover the older implementation and local adapter paths. The current handoff was measured for answer quality and reader tokens. [Warm read timing samples](../pr104-round2-3d47acf1/evidence/database_read_latency.json)

## Lifecycle and isolation

- AIKOQL structured operations and PostgreSQL application SQL passed six lifecycle checks each. They covered reading the successor, historical approvals, dependent invalidation, retraction, two-source lineage, and conflict visibility.
- The separate Mem0 and Graphiti native extraction probe covered one two-note chronological update. Both returned the old and replacement facts. It used a local extractor and has a different scope from the structured lifecycle test.
- The Round 3 regression suite covers canonical session search, external generated copies with CRLF and a BOM, independent owner indexes, and restart when the destination is empty, stale, conflicting or missing its index.
- Native handoff integration tests cover technical values, near-duplicate pressure, structured decisions, incomplete conflict evidence, numeric citations, and multiline source labels.

[Lifecycle evidence](../pr104-round2-3d47acf1/evidence/decision_lifecycle_comparison.json), [native peer probe](../pr104-peer-comparison-3d47acf1/evidence/native-pilot.json)

## Fresh Codex-to-Codex MCP handoff

A local Codex writer called `agent_memory` to store one generated checkpoint for six fictional workstreams. A separate ephemeral Codex process opened the same test database through stdio MCP, read the pinned checkpoint, and received only the questions in its prompt. Both recorded MCP calls completed, and the fresh reader passed **6/6** on exact answers and citations in both runs. The repeat also verified the requested key and revision, the stored response, and the reader's checkpoint response. These six cases are the first six frozen workstreams, with one example from each family. This tests `agent_memory` checkpoints. The score and token table above covers the separate `recall` handoff format.

Only the test invocation enabled and approved the `agent_memory` tool for the disposable server. User configuration and cloud data were outside the test. [Codex tool approval settings](https://learn.chatgpt.com/docs/config-file/config-reference), [first run](evidence/codex-mcp-handoff.json), [repeat with protocol assertions](evidence/codex-mcp-handoff-repeat.json)

To replay the smoke from benchmark checkout `ee8b53a6` with a signed-in Codex CLI, run:

```bash
PYTHONPATH="$PWD" python "$REPORT/codex_mcp_handoff.py" \
  --aikoql "$AIKOQL_BIN" --out "$OUT/codex-mcp-handoff.json"
```

## Local and CI tests

| Test | Result |
|---|---|
| Focused MCP suites on the combined code | 94 passed across recall, memory scopes, HTTP, tenant probes, and stdio |
| Studio Next browser | Passed sign-in, appearance controls, native date inputs, CSP, and the benchmark display checks |
| Initial local workspace run | 1,197 passed before Cargo stopped after an audit-retention integration timeout waiting for `/health` |
| Isolated audit rerun | All 10 tests passed. The audit suite also passed during the workspace retry |
| Prior PR #104 CI at `4820dea2` | 28 checks passed, including Linux workspace, coverage, SDK contracts, Docker, and connector certification. Windows was in progress at capture. |

The four-thread workspace retry passed the original audit failure and uncovered three other failures. The new recall descriptions put the core MCP tool list at 9,306 bytes against a 9,216-byte limit. Shorter descriptions brought it to 9,171 bytes and kept the handoff contract. The HTTP authorization sweep and OSS quickstart hit `embedding model busy` on a host with a configured embedding model. Both test servers now use isolated empty model directories with automatic installation disabled. The authorization assertions, positive search checks, and seven quickstart steps are unchanged.

The follow-up passed all four tool-profile tests, all 11 recall tests, the HTTP sweep, both OSS quickstart tests, and the generated registry check. The original workspace retry started before these corrections. See the latest GitHub checks for the consolidated revision. [Focused test evidence](evidence/local-focused-tests.json), [initial local run](evidence/local-workspace-initial.json), [workspace follow-up](evidence/workspace-follow-up.json), [prior CI snapshot](evidence/pr104-round-three-ci.json)

## Scope limits

Antigravity reported quota and rate-limit errors with Claude. Hosted reliability, managed peer configurations, and a live Codex–Antigravity handoff remain outside the verified results. [Antigravity diagnostics](../pr104-recall-follow-up-44cfc577/evidence/antigravity-readiness.json)
