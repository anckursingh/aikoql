# Review misses

The learning loop of the review policy in `AGENTS.md`. Each row is a blocker that a reviewer found
after a change was handed over for review: a miss of the policy. It records the class that was missed
and the checklist item or gate added so the class is caught in every change. It records the process
miss only, not design detail.

| Date | Change | What was missed | Class | Checklist item or gate added |
|---|---|---|---|---|
| 2026-12-12 | #76 | A rule was not enforced at the lowest common layer | Enforcement layer | Item 2 |
| 2026-12-12 | #77 | A test did not enter through the production entry point; the upgrade path was not exercised | Production entry point; upgrade | Items 3 and 4 |
| 2026-12-12 | #77 | An error was not classified before acting on it | Error classification | Item 8 |
| 2026-12-12 | #78 | A caller-supplied value was trusted without validation | Forgery | Item 1 |
| 2026-12-12 | #78 | Work was not bounded before a limit applied; a boundary limit was accepted as a known shortcut | Bounded before budget; no shortcuts | Items 5 and 10 |
| 2026-12-12 | #78 (found before hand-over) | Claims were not re-checked after a merge | Consistency; merge interaction | Items 7 and 9 |
