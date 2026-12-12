# CLAUDE.md

Agent guidance for this repo lives in **AGENTS.md** — read it first.
Non-negotiable: TDD RED-first; one milestone = one commit set; any commit
stream ends with the dogfood re-stamp of `docs/PR6-TDD-DISPOSITIONS.md` as
the tip (`python scripts/dogfood-review-loop.py full`); ask the user before
every push (and every force push), every time: approval of one push does not
cover the next.

Every change, of any kind, follows the **Review policy** in AGENTS.md: plan
review against the boundary checklist, red team by test, an independent
whole-feature review, a second review, a full re-review after any fix, a merge
interaction check, then green CI. Nothing goes to review before every stage
has passed on the exact pushed commit.
