# AIKOQL scoped recall and native handoff

This follow-up compares the AIKOQL engine after the Round 3 correctness fixes at `4820dea2` with the recall implementation at `44cfc577`.
Both used local debug builds. The evidence records the exact binary and fixture SHA-256 values. The follow-up guard at `7bbff4c4` preserved every required source set in a retrieval-only rerun, including the native handoff. [Structured-field guard evidence](evidence/structured-field-guard.json)

| Arm | Held-out strict | Exact duplicates strict | Near-duplicates strict | Held-out uncached Codex input | Near-duplicates stale answers |
|---|---:|---:|---:|---:|---:|
| AIKOQL baseline compact | 60/60 | 11/12 | 2/12 | 27,764 | 2 |
| Ranked compact | 60/60 | 12/12 | 12/12 | 28,001 | 0 |
| Native handoff | 60/60 | 12/12 | 12/12 | 19,823 | 0 |

Near-duplicate cases with all required sources recovered moved from **0/10** to **10/10** in ranked compact and **10/10** in native handoff. The frozen exact-duplicate pass also recovered all ten answerable source sets with both new formats.
Native handoff used **28.6% fewer uncached Codex input tokens** than baseline compact on the held-out pass, with identical strict answers.

The earlier peer run scored Mem0 60/60 held-out, 4/12 exact and 4/12 near. Graphiti scored 60/60, 2/12 and 2/12. The earlier PostgreSQL full-text path scored 60/60, 12/12 and 2/12. The new AIKOQL run leads the near-duplicate comparison and ties the strongest exact and held-out scores. The earlier full-source context still used fewer uncached tokens on short held-out notes. [Mem0 and Graphiti](../pr104-peer-comparison-3d47acf1/README.md), [PostgreSQL and Markdown](../pr104-round2-3d47acf1/README.md)

All arms used up to four sources, a 768-token estimated server budget, the same frozen cases, and the same Codex reader and strict scorer. Strict means the answer status, exact values and exact citations all match.
The handoff arm reads the native response and maps numbered records to the existing fixture citations within its single trust fence. The model-facing bytes in this report are that projection. Reader token counters include the surrounding prompt and depend on provider cache state.

The feature defers repeated records and copies whose only change is a recognized ordinal footer. It keeps deferrals as backfill and preserves substantively different notes and recorded conflict sides. The engine can signal that a returned conflict has a missing side. This signal describes the current response. Observed timestamps within one second of commit are treated as ingestion-time stamps for duplicate ordering.

The fixed corpora were available during development. Each stress score uses one matched batch per arm. These measurements cover local Codex retrieval and answering. Antigravity's Claude readiness check returned quota and rate-limit errors, so a generated bidirectional handoff remains unscored. Lock striping and adaptive expansion beyond the existing bounded candidate pool remain separate follow-ups.

## Reproduce

From the [benchmark checkout at ee8b53a6](https://github.com/anckursingh/aikoql-benchmarks/tree/ee8b53a690185a2d7f35a4fe724e6371a8705240), with a signed-in Codex CLI, point `BASELINE_BIN` and `CANDIDATE_BIN` at the two debug executables. Set `REPORT` to this folder and `OUT` to your output folder.

```bash
mkdir -p "$OUT"
for corpus in heldout-v1 stress-v1 near-duplicate-v1; do
  PYTHONPATH="$PWD" python "$REPORT/compare_round3.py" \
    --baseline "$BASELINE_BIN" --candidate "$CANDIDATE_BIN" \
    --corpus "datasets/session-memory/$corpus.json" --out "$OUT/$corpus.json"
done
```

[Held-out evidence](evidence/heldout-v1.json), [exact duplicates](evidence/stress-v1.json), [near-duplicates](evidence/near-duplicate-v1.json), [Antigravity readiness](evidence/antigravity-readiness.json)
