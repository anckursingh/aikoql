# Code knowledge-base benchmark results

Produced by `benchmarks/scripts/code_kb_bench.py` on AIKOQL's own Rust source (13,000 entities), Apple silicon.

**The final test (use these for claims)**: `2026-11-18-test-*.json`. 0.5.1 (`base-*`) and 0.5.2 (`final-*`) on the same
questions, never used for tuning: `code-kb-blindB-questions.json` (50 functions sampled at random, questions written
from the function bodies) and three generated sets (seeds 5, 6, 7; 200 each), embeddings (`*-embed`) and keyword-only
(`*-noembed`), budget 2000. Each file keeps per-question ranks, so builds can be compared question by question.
The 0.5.1 embedding run retried until semantic scoring was on (0.5.1 silently drops it while its model is busy).
blind-B's accuracy was seen once for the final configuration before this run (while timing it); nothing was chosen
from it.

**Tuning data (do not quote as a test)**: `2026-11-18-engine-crates*.json` and `*-cloud-crates.json` are earlier runs,
with earlier builds, on the generated seed-1 set and the authored questions used while the changes were designed.
`code-kb-authored-questions.json` and `code-kb-blind-questions.json` were also used to choose between variants.

Reproduce: `python3 benchmarks/scripts/code_kb_bench.py --binary BIN --repo . --subdir crates --questions-file
benchmarks/code-kb-blindB-questions.json --budget 2000 --configs embed`.
