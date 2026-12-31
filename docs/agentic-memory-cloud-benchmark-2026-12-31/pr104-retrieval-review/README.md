# PR #104 retrieval and reliability review

The recommendations assessed d9eff24. This review also checked the changes already on PR #104 at 98c1ea73 and exercised the recall, session, and storage paths affected by this update.

| Recommendation | Status and evidence |
| --- | --- |
| Memory isolation and migration | Already present. Named memory, checkpoint, and scoped retrieval regressions cover tenant, owner, session and run boundaries. Storage snapshot checks cover interrupted restore. |
| Deterministic ranking and near-duplicate diversification | Scoped recall already put distinct evidence ahead of exact copies and repeated ordinal templates. This update also handles whitespace variants of the same versioned source passage while preserving different revisions, source locations, and decision text. |
| Evidence-aware ranking and query intent | Explicit decision intent uses authority and confidence within a comparable relevance band. Procedural intent defaults to the existing memory type filter. Session resume, source compilation and graph traversal retain their specialized entry points. |
| Adaptive retrieval and completeness | Scoped compact recalls can opt into one bounded expansion when a saturated pool leaves distinct results or required evidence missing. Expansion keeps the caller's scope and output limits. Bounded required KOIDs enable evidence status in the response. That status describes the selected records and visible conflicts. |
| Context encodings | Full, compact and single-fence handoff already existed. References mode adds citation-only output. Auto chooses the smaller estimated context between equivalent compact and handoff outputs. Estimates include the response metadata and exclude client framing and prompt overhead. |
| Markdown recovery and writer concurrency | Named managed writes now mark the canonical record so startup can reconstruct missing or stale projections. The same owner serializes writes. Different owners can proceed independently, and erasure and recovery share an exclusive maintenance lock. Explicit external roots also serialize to cover directory aliases. |
| Temporal retrieval | A bounded historical read by known KOID is available through recall. Current and historical authorization both apply. Historical corpus search and historical conflict graph reconstruction remain open. |
| Owner and conflict indexes, projection jobs, and caching | Existing storage indexing and snapshot recovery are in place. Dedicated owner/name and conflict indexes for the MCP lookup paths, paged projection reconciliation, a durable online worker, and revision-aware caching remain open. |
| Repository handoff, engineering ontology and onboarding | Native checkpoints, structured coordination, workstream labels, procedural memory, and MCP setup already exist. A standardized repository/branch handoff, failed-attempt ontology, and dedicated install, diagnostics and evaluation commands remain open. |
| Independent benchmarks and governance | Existing runs cover frozen synthetic retrieval cases and Codex handoff. Independent public workloads, representative concurrency and scale, and an enterprise stress matrix remain open. |

## Retrieval regression

Each row counts queries for which the result contained every expected source. Extra sources are allowed. A case with no required sources passes this coverage metric by definition. The historical baseline is the prior ranked candidate with its candidate guard. The updated candidate used default ranking for compact and native handoff. Both used the same synthetic fixtures, query set, result cap and token estimate budget.

| Dataset | Prior ranked compact | Updated ranked compact | Updated native handoff |
| --- | ---: | ---: | ---: |
| Held out | 60/60 | 60/60 | 60/60 |
| Stress | 12/12 | 12/12 | 12/12 |
| Near-duplicate | 12/12 | 12/12 | 12/12 |

This comparison checks source selection. The new options have targeted tests for bounded widening, citation parity, authority, historical authorization and projection recovery. Model-answer correctness and provider token usage belong to the separate runs in the [combined validation](../pr104-combined-validation/README.md). These fixture results do not establish relative performance at production scale.
