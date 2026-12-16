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
| 2026-12-16 | #89 | A reviewed import's next governed edit was not exercised | Post-transition lifecycle | Item 11 |
| 2026-12-16 | #89 | Repeated references expanded beyond the output budget before persistence | Expansion budget | Item 12 |
| 2026-12-16 | #89 | Distinct names resolved to one physical key without a collision check | Many-to-one mapping | Item 13 |
| 2026-12-16 | #89 | Accepted nested metadata was omitted from the strict loss inventory | Nested loss inventory | Item 14 |
| 2026-12-16 | #89 | The reviewed candidate and committed definition were not compared section by section | Preview-to-commit parity | Item 15 |
| 2026-12-16 | #89 | An additive batch could overwrite a stored declaration with the same identifier | Additive identifier collision | Items 13 and 15 |
| 2026-12-16 | #89 | Pairwise collision checks made a bounded batch quadratic under the publication lock | Repeated batch scan | Item 12 |
| 2026-12-16 | #89 | Swapped input-to-source assignments reused one proposal run identity | Association erased by deduplication | Item 13 |
| 2026-12-16 | #89 | Batch adoption checked only proposal count, allowing a later proposal to replace one recorded candidate | Missing immutable membership | Item 15 |
| 2026-12-16 | #89 | A same-ID stored run bypassed planned manifest comparison and falsely reported a new import as recorded | Unverified retry shortcut | Item 15 |
| 2026-12-16 | #89 | An approval remained valid after a proposal's provenance changed | Stale approval version | Item 15 |
| 2026-12-16 | #89 | A new run manifest field broke unchanged retries of previous-release discovery records | Upgrade retry compatibility | Item 4 |
| 2026-12-16 | #89 | Exact import retry checks also rejected generic model-assisted discovery retries with changed outputs | Retry semantics by run type | Item 15 |
| 2026-12-16 | #89 | Exact import retries accepted changed reviewer-facing evidence and proposal metadata under stable content IDs | Incomplete record comparison | Item 15 |
| 2026-12-16 | #89 | An imported proposal's referenced evidence could change after approval because empty caller evidence lists produced no pins | Implicit review evidence unpinned | Item 15 |
