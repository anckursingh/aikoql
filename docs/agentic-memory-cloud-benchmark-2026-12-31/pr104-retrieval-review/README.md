# PR #104 retrieval and reliability review

The recommendations assessed d9eff24. This review also checked the changes already on PR #104 at 98c1ea73 and exercised the recall, session, and storage paths affected by this update.

| Recommendation | Status and evidence |
| --- | --- |
| Memory isolation and migration | Already present. Named memory, checkpoint, and scoped retrieval regressions cover tenant, owner, session and run boundaries. Storage snapshot checks cover interrupted restore. |
| Deterministic ranking and near-duplicate diversification | Scoped recall already put distinct evidence ahead of exact copies and repeated ordinal templates. This update also handles whitespace variants of the same versioned source passage while preserving different revisions, source locations, and decision text. |
| Evidence-aware ranking and query intent | Explicit decision intent uses authority and confidence within a comparable relevance band. Procedural intent defaults to the existing memory type filter. Session resume, source compilation and graph traversal retain their specialized entry points. |
| Adaptive retrieval and completeness | Scoped compact recalls can opt into one bounded expansion when a saturated pool leaves distinct results or required evidence missing. Expansion keeps the caller's scope and output limits. Bounded required KOIDs enable evidence status in the response. That status describes the selected records and visible conflicts. |
| Context encodings | Full, compact and single-fence handoff already existed. References mode adds citation-only output. Auto chooses the smaller estimated context between equivalent compact and handoff outputs. Estimates include the response metadata and exclude client framing and prompt overhead. |
| Markdown recovery and writer concurrency | Named managed writes mark the canonical record. A bounded startup page and a periodic online worker reconstruct missing or stale projections. The same owner serializes writes. Different owners can proceed independently, and erasure and recovery share an exclusive maintenance lock. Explicit external roots also serialize to cover directory aliases. |
| Temporal retrieval | A bounded historical read by known KOID is available through recall. Current and historical authorization both apply. Discovery now searches the complete authorized Memory partition. Historical conflict graph reconstruction remains open. |
| Owner and conflict indexes, projection jobs, and caching | Named memories and unresolved conflicts now have commit-maintained lookup entries. Reads reauthorize current records and fall back when the index is stale or field encryption is enabled. Shared-name lookup for an unscoped administrator also uses the authorized scan. Online projection repair uses the committed markers as its durable work list. Provider-scoped embedding caching is described below. Authorized retrieval-result caching remains open. |
| Repository handoff, engineering ontology and onboarding | Handoff receipts now carry optional repository, revision, branch, work status and failed-attempt context. Native checkpoints, workstream labels, procedural memory and MCP setup already exist. The MCP connection check is described below. A standalone engineering ontology, handoff acknowledgement lifecycle, and dedicated install and evaluation commands remain open. |
| Independent benchmarks and governance | Existing runs cover frozen synthetic retrieval cases and Codex handoff. The public LongMemEval-S results and local HA rehearsal are below. Live production validation and the enterprise stress matrix remain open. |

## Retrieval regression

Each row counts queries for which the result contained every expected source. Extra sources are allowed. A case with no required sources passes this coverage metric by definition. The historical baseline is the prior ranked candidate with its candidate guard. The updated candidate used default ranking for compact and native handoff. Both used the same synthetic fixtures, query set, result cap and token estimate budget.

| Dataset | Prior ranked compact | Updated ranked compact | Updated native handoff |
| --- | ---: | ---: | ---: |
| Held out | 60/60 | 60/60 | 60/60 |
| Stress | 12/12 | 12/12 | 12/12 |
| Near-duplicate | 12/12 | 12/12 | 12/12 |

This comparison checks source selection. The new options have targeted tests for bounded widening, citation parity, authority, historical authorization and projection recovery. Model-answer correctness and provider token usage belong to the separate runs in the [combined validation](../pr104-combined-validation/README.md). These fixture results do not establish relative performance at production scale.


## Indexed recall and recovery follow-up

The same corpus passed again with the indexed candidate. Compact and native handoff covered all required sources in 60 of 60 held-out, 12 of 12 stress, and 12 of 12 near-duplicate cases. This is a source-selection regression check.

The local tests exercise transactional rename, a stale journal marker, rebuild on reopening, erase, scope boundaries, conflict recall, repair beyond the first page, and bounded repository handoff context. The live repair test removes an existing managed projection without restarting the server. Handoff tests cover expired claims, receipt authorization, and rollback when receipt validation fails. Structured handoff uses a single transaction on types without field encryption policies. Engineering context is unavailable for field-encrypted task or receipt types. The existing handoff operation retains its two encryption-aware writes there.

Online repair is eventually consistent. It scans existing memory type entries in small pages and revalidates the current owner and marker before publishing files. A canonical marker survives restart, so repair needs no separate queue or duplicate copy of memory. Older flat-file attribution can still scan canonical memory records, including tombstones, when an actual legacy file needs migration. Complete search across historical corpora, authorized result caching, and production-cluster benchmarking are still open.


## Historical discovery, cache, and connection diagnostics

The Windows, Linux, performance and coverage CI jobs exposed a bootstrap incompatibility. The index backfill used a bounded-scan method that the workload counter and metric-query storage adapters did not implement. Backfill now uses the shared cursor API. The storage workload and all 23 metric-query tests passed locally after the change.

Historical recall can discover `Memory` records across the caller's entire tenant partition without pre-known KOIDs. An optional workstream narrows matches at the historical time. Reads check access and run scope at both times, including records that were retyped after the requested time. Discovery returns a retryable error on a journal change, a stale standby checkpoint or a 10-second scan deadline. A completed scan reports its ranked response window separately from the token limit. Explicit KOIDs still select exact historical versions.

Query embeddings can be reused for 30 seconds within one installed provider, model, tenant, principal, and run. The cache stores at most 64 finite vectors. Every request still selects records and checks authorization from current state. `aikoql mcp-check URL` can verify an HTTP MCP handshake using a supplied bearer credential and report memory tools advertised on the first page.

## Independent LongMemEval-S retrieval run

The local run covered all 470 answerable cases from the cleaned LongMemEval-S split. It excluded 30 abstention cases, used one stored record per conversation session, and loaded 22,407 session instances across isolated cases using four workers. Both arms used the same labeled evidence sessions and top-10 cutoff. AIKOQL used keyword recall and reference-only output within a 4,096-token estimated response budget. The offline baseline used BM25 with k1 = 1.2 and b = 0.75. [LongMemEval dataset and schema](https://github.com/xiaowu0162/LongMemEval#-dataset-format)

| Metric | AIKOQL text recall | BM25 |
| --- | ---: | ---: |
| At least one labeled session in top 10 | 460/470 (97.87%) | 461/470 (98.09%) |
| Every labeled session in top 10 | 421/470 (89.57%) | 424/470 (90.21%) |
| Mean fraction of labeled sessions retrieved | 94.45% | 94.88% |
| Mean reciprocal rank at 10 | 0.8916 | 0.9081 |

BM25 retrieved every labeled session in three more cases and ranked the first relevant session higher on average. The AIKOQL debug build returned a median estimated 777 tokens per response in 358 ms with four local workers. This measures retrieval and citation output on isolated cases. Answer correctness, model token billing, and production-cluster capacity require separate measurements. The earlier 84 synthetic cases retained baseline required-source coverage.

Dataset SHA-256 `d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442`. Benchmark binary SHA-256 `7378019d20d042504ffbc4dba2c51a623e9a73e97168c1c9f611e7f756fe54f6`. [Per-case scores](longmemeval-retrieval-results.csv) and [runner](longmemeval_retrieval.py).

To reproduce, use the public cleaned S JSON, a local AIKOQL binary, and AKBench commit `ee8b53a690185a2d7f35a4fe724e6371a8705240` on `PYTHONPATH`.

```bash
AIKOQL_MODEL_AUTO_INSTALL=0 AIKOQL_EMBEDDING_PROVIDER=candle \
  python longmemeval_retrieval.py --data longmemeval_s.json --binary /path/to/aikoql \
    --per-family 500 --workers 4 --out longmemeval.json
```


## Full historical recall and local HA rehearsal

The historical scan pages through the exact tenant partition. It keeps only the best ranked candidates between pages and reports its `k + 1` packing window. Decision intent breaks equal-relevance ties by authority and evidence confidence. The tests cover evidence beyond the former 256-row boundary, historical type changes, no-workstream discovery, and rejection when the journal changes mid-scan.

The local rehearsal used the repository's two-pod Helm HA chart with separate PVCs, a TLS replication stream, and an isolated namespace on one ARM64 kind node. Both running binaries matched the checksum from the source build. The test verified TLS against the chart-generated CA, rejection of an invalid bearer, and authenticated MCP reads and writes. The namespace and synthetic test data were removed after the rehearsal.

| Check | Observed result |
| --- | --- |
| Corpus size | 1,025 Memory records within the test partition |
| Historical read past the old cutoff | Returned the original version after 1,024 earlier rows |
| Concurrent discovery | Four clients completed 40 reads. Median 29.5 ms, p95 36.1 ms |
| Standby before failover | Returned the same historical version |
| Lease transfer after evicting the test leader | Observed the other pod as holder after 1.33 s |
| Promoted node | Returned the historical version and committed a new write using a fresh MCP session |

The ARM64 debug candidate used the normal feature set with FP16 enabled for the local target. The measured lease time ends at observing the new holder. MCP verification followed a fresh port-forward after promotion. These measurements describe the local rehearsal. Live AWS behavior and production capacity remain unverified.

The 84-case retrieval regression preserved prior required-source coverage. The Windows redirect fixture now consumes the HTTP request body before closing its socket. [Cluster evidence](historical-ha-evidence.json)
