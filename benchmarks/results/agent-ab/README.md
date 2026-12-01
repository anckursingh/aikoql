# Task-level A/B: does an agent do better with AIKOQL?

`agent_ab.py` runs a headless Claude Code agent (`claude -p`, model `sonnet`) on the same 24 questions in three arms:
A file tools only (Read, Grep, Glob); B the same plus AIKOQL with `--tool-profile code` and the guide's usage rules; C
the same plus AIKOQL with the default 111-tool profile. The task: find the function that does X, answer
`<name> | <file>`. Questions are every other one of `benchmarks/code-kb-blindB-questions.json`; the corpus is a frozen
750-file copy of AIKOQL's own Rust source. Result file: `2026-11-19-sonnet-blindB-n24.json` (+ `.log`).

| arm | correct | median tokens | median turns | median s | mean $/run |
|---|---|---|---|---|---|
| A files only | 22 / 24 | 41,176 | 3.5 | 8.2 | 0.055 |
| B + code profile | 22 / 24 | 33,766 | 2.0 | 6.7 | 0.062 |
| C + default profile | 21 / 24 | 76,176 | 2.0 | 7.3 | 0.066 |

Paired: B found 1 question A missed and A found 1 that B missed. B used a median 7,700 fewer tokens than A on the same
question; C used 35,000 more than A.

**Read it carefully.** 24 questions, one run each, one model, one project: a direction, not a significance test. The
task (name a function from a description) is the best case for a lookup tool; real work edits code. A 750-file project
is small enough that grep already succeeds 91% of the time in 3.5 turns; independent reports say tools like this help
more as the project grows, and can cost more on small ones. "Tokens" includes cache reads; "$" is dominated by the cold
start of each run (the extra tool definitions are written to the prompt cache), so a long session would pay that once.
Supported: fewer round trips at equal accuracy, and the `code` profile matters a lot. Not supported: a saving in dollars.
