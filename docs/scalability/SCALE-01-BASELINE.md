# SCALE-01 — point-read structural baseline

SCALE-01 records the work already performed by the storage engine before
changing its lookup or sharding design. It adds cumulative counters for
`Db::get_object`: calls, segment-ID comparisons during placement resolution,
and segment probes after a direct lookup misses. `Db::get` already exposes
`segments_considered` through `read_path_stats()`.

Run the reproducible small case with:

```text
cargo test -p aikoql-storage-v2 --test scale01_lookup -- --nocapture
```

On an eight-segment database with compaction disabled, one direct read of an
object placed in the newest segment performs eight segment-ID comparisons and
no fallback probes. A missing key on that object probes eight segments after
its direct anchor misses. One generic read of a key in the oldest segment
considers eight segments. The directory's three map capacities accounted for
1,216 bytes in the observed run (printed dynamically by the test). These are structural observations, not latency or memory
forecasts for a large database.

The direct path resolves ObjectId → LogicalId → ReplicaId in resident maps,
then searches `segment_records` linearly for the placement's segment ID. Its
direct block anchor bounds entry decoding once the segment is found. The
generic path considers segments newest first and can skip work using ranges
and blooms. A future segment-ID table can remove the direct path's linear
comparison count. A future shard router must preserve identity, placement,
version, and authorization semantics while bounding the segments examined
per read.

Existing larger-scale evidence is in
`artifacts/storage-engine-v2/result-1m-aikoql-v2.json` and the opt-in
`identity_stress.rs` and `kse_m7_v2_workloads.rs` suites. Those suites measure
different workload shapes; their timings should not be mixed with this fixture.
The SCALE-01 counters are cumulative and advisory under concurrent reads, so
per-request deltas should be taken only in isolated benchmark runs.
