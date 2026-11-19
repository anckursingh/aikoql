# SWE-bench Verified localization A/B: PARTIAL, NOT A RESULT

Run by `benchmarks/scripts/swe_localization.py` (25 instances, two arms: file tools alone vs plus AIKOQL `code`
profile; Django 3.2, SymPy 1.1 and scikit-learn 0.22 snapshots, all indexed with embeddings).

**Only the 10 Django instances produced real runs.** Every SymPy and scikit-learn run (30 of 50) ended in about two
seconds with 0 tokens and $0, i.e. the agent call failed at once (cause not yet established; the usage limit of the
account may be the reason). The script counted them as misses, so its printed totals (A 9/25, B 6/25) are meaningless
and must not be quoted. The script should treat an errored agent call as an error, not a miss.

On the 10 Django instances only (one run each, a direction at best): file-level hit A 9/10, B 6/10 (B found none that A
missed, A found 3 that B missed); median tokens A 62,523, B 95,362; median turns 5.5 vs 6.0. That is NOT evidence that
AIKOQL helps on a large project; if anything it points the other way and needs a proper re-run.

To re-run: fix the error handling, then run the SymPy and scikit-learn instances (and ideally repeat each run).
