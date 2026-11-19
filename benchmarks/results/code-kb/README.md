# Code knowledge-base benchmark results

Produced by `benchmarks/scripts/code_kb_bench.py` on AIKOQL's own Rust source (13,000 entities), Apple silicon.

**The final test (use these for claims)**: `2026-11-19-test-*.json`. 0.5.1 and 0.5.2 each indexed the same frozen copy
of the source (the commit the work was built on) and answered the same frozen questions, never used for tuning:
`code-kb-blindB-questions.json` (50 functions sampled at random, questions written from the function bodies) and
`code-kb-test-gen-s5|s6|s7.json` (generated from doc comments, 200 each). Embeddings and keyword-only, budget 2000.
Each file keeps per-question ranks, so builds can be compared question by question. Compare by question name:
generated sets drawn from a changing tree are NOT the same questions, which invalidated an earlier comparison.
The 0.5.1 embedding run retried until semantic scoring was on (0.5.1 silently drops it while its model is busy).
The 0.5.2 figures are from after a tie-handling bug fix found in review. blind-B's accuracy was seen once for the
final configuration, mid-way, while timing it; nothing was chosen from it.

**Tuning data (do not quote as a test)**: `2026-11-18-engine-crates*.json` and `*-cloud-crates.json` are earlier runs,
with earlier builds, on the generated seed-1 set and the authored questions used while the changes were designed.
`code-kb-authored-questions.json` and `code-kb-blind-questions.json` were also used to choose between variants.

Reproduce: index a copy of the source with each binary, then `python3 benchmarks/scripts/code_kb_bench.py --binary BIN
--repo COPY --subdir crates --questions-file benchmarks/code-kb-blindB-questions.json --budget 2000 --configs embed
--reuse-kb INDEX --reuse-koid KOID`.
