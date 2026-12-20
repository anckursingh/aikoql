# TASK-015 P1-1 all-source federation blind red-team report

**Date:** 19 December 2026
**Auditor:** independent read-only `research` subagent (`e4ca5891-1be4-4ec3-bbd1-d59df4379025`), zero prior context about the implementation.
**Summary:** 12 findings (3 P0, 7 P1, 2 P2) — **11 fixed**, **1 matches existing runtime contract**.

| # | Severity | Area | Finding | Disposition |
|---|---|---|---|---|
| 1 | P0 | `clickhouse/src/lib.rs` | Matched struct `Failed` as non-existent enum variants | **Fixed** — `.map_err(\|e\| e.msg)?` |
| 2 | P0 | `clickhouse/src/lib.rs` | Missing `use std::io::{BufRead, Read};` | **Fixed** |
| 3 | P0 | `semantic_query.rs` | Unconditional `p.mapping.as_ref().unwrap()` on `has_federated_right` | **Fixed** — returns `Err("federated join requires a left mapping")` |
| 4 | P1 | `mongodb/src/lib.rs` | `props.retain` dropped projected nested dotted paths | **Fixed** — retains matching keys and dotted prefixes |
| 5 | P1 | `mongodb/src/lib.rs` | Overlapping parent+child projections collided | **Fixed** — runs paths through `covering(&refs)` |
| 6 | P1 | `mongodb/src/lib.rs` | Skipped stored-collection check (views/system collections) | **Fixed** — checks `CollectionType::Collection \| Timeseries` |
| 7 | P1 | `clickhouse/src/lib.rs` | Omitted stored-table engine check | **Fixed** — allows `*MergeTree`, `Memory`, `Log`, `TinyLog`, `StripeLog` only |
| 8 | P1 | `federated.rs` | Post-join `GROUP BY` reads left-side fields only | **Documented** — matches existing runtime contract (`ordering_or_grouping_by_a_joined_class_field_is_refused`) |
| 9 | P1 | `mongodb/src/lib.rs` | Non-null `$ne` included `null`/missing docs | **Fixed** — emits `$and: [{ $ne: null }, { $ne: val }]` |
| 10 | P1 | `federated.rs` | `GROUP BY` key used raw `format!("{key:?}")` (`-0.0` != `0.0`) | **Fixed** — normalizes through `value_key` |
| 11 | P2 | `clickhouse/src/lib.rs` | Expression `sorting_key` could collide on replacing engines | **Fixed** — falls back to `content_identity` unless all keys are plain columns |
| 12 | P2 | `neo4j/src/lib.rs` | Missing `elementId` collapsed to `""` and `"labels"` overwrote node property | **Fixed** — returns `Err` on non-string `elementId`, uses `entry("labels").or_insert_with(...)` |
