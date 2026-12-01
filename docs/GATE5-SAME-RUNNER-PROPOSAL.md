# The 1M gate-5 ratio: why it fails on `main` too, and a proposal (AK-3)

For a decision. Nothing here is implemented. Source: AK-3 of `ASSESSMENT-CRM-AGENT-MEMORY.md`. Written 2026-11-29.

## What the gate does

`scripts/gate5-check.py` takes the p50 of two point reads (`KO get (W1)` and `head get (W2)`) from a fresh 1M-object run and divides each by the same p50 in a **committed** baseline
(`artifacts/storage-engine-v2/result-1m-aikoql-v2.json`). A ratio over 1.5 fails (within 1% of it is "REDLINE"). The job (`.github/workflows/benchmark.yml`, `guard`) runs on `windows-latest`,
takes about three hours per pull request, and has a 360-minute cap.

## What the report found

| Run | KO get | head get | Bound |
|---|---|---|---|
| Pull request #56 | 1.49x | 1.53x | 1.5x |
| `main`, scheduled 16 November (`da2df65`) | 2.03x | 1.73x | 1.5x |

PR #56 changes nothing under `crates/storage` or `crates/kernel`, and `main` fails the same gate, so the PR very likely did not cause it. Two commits to those folders reached `main` after that scheduled run.

## Why the ratio cannot tell a slow runner from a slow engine

The numerator is measured on whatever GitHub runner the job lands on today; the denominator was measured on a different machine on a different day. The script's own comment says "same-runner P50s are stable",
but the two numbers are not from the same runner. A 1.5x bound on a single p50 of a nanosecond-scale read, across two machines, is inside the machine-to-machine spread of shared Windows runners. Whether the
engine or the runner is slower is **not established** by this gate; the data we have (two failing runs, one of them on `main`) cannot separate the two.

## Options

1. **Same-job A/B (recommended in principle, too long as stated).** In one job, build the merge base and the pull request head and run the same 1M workload on both, on the same machine, back to back, and compare
   them. This removes the machine from the ratio. Cost: two 1M runs, about six hours, over the 360-minute cap. To fit, run the A/B on a smaller dataset (for example 100k objects, which should take minutes) and
   keep the 1M run as weekly evidence only (it already runs weekly with the RSS measurement). Whether 100k reproduces the 1M point-read behaviour has to be checked once, on one machine, before relying on it.
2. **Interleaved A/B in one process.** Build both versions as two binaries and alternate short runs of each (A, B, A, B ...), comparing medians. It needs no baseline file and cancels drift within the job; it needs
   the harness to be driven from outside `cargo test`.
3. **Keep the committed baseline but record the runner.** Store the CPU model and the runner image with the baseline, fail the gate only when the fresh run is on a matching runner, and otherwise report without failing.
   Cheapest, but it only turns the gate off on most runs.
4. **Widen the bound.** The two failing ratios are 1.49x to 2.03x; a bound of 2.5x would pass them. It would also stop catching a real 2x regression. Not recommended.

## What is needed to choose

One day on a single machine: run the 1M workload and a 100k workload at the merge base and at the head of this pull request, three times each, and compare the spread. If the 100k spread between two runs of the same
commit is well under the 1.5x bound, option 1 on 100k is sound. Until then the right reading of a red gate-5 on this branch is "not established", as the report says.

## What it costs in CI

Per `minimise credit-limited CI runs`: this needs no extra runs to decide (the day above is on one machine). Implementing option 1 changes the guard job and adds a second build to it; one trial run of the new job is
needed to confirm it passes on the merge base against itself.
