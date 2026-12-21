# SCALE-04 — key-range pruning across L0 and non-routable manifests

Before SCALE-04, `batch_segment_indices` binary-searched sorted, non-overlapping L1
prefixes (SCALE-03) but still unconditionally appended every trailing L0 segment — and
when a manifest was not a routable L1 prefix (uncompacted L0, interleaved levels, or
overlapping L1), it fell back to iterating every segment in the manifest.

SCALE-04 prunes segments whose `[key_min, key_max]` range covers none of the requested
keys in both branches of `batch_segment_indices`:
- **Routable L1 + trailing L0:** binary-searches L1 as in SCALE-03, then appends only
  trailing L0 segments that overlap at least one requested key.
- **Non-routable manifests (uncompacted L0, interleaved, or overlapping L1):** emits
  only segments overlapping at least one requested key, preserving ascending manifest
  order so callers still iterate newest-first.

This preserves MVCC shadowing, tombstone precedence, and equal-key boundary semantics
without requiring compaction to complete first.

Run the structural regressions:

```text
cargo test -p aikoql-storage-v2 --test scale01_lookup --test scale02_segment_index --test scale03_l1_routing --test scale04_l0_pruning
```

In the SCALE-01 8-segment L0 fixture, reading `b"generic-0"` now examines **1**
segment instead of **8**. In `scale04_l0_pruning`:
- A single-key read over 8 disjoint L0 segments considers **1** segment.
- A gap key considers **0** segments.
- A two-key batch considers **2** segments.
- Reading an L1 key with 4 disjoint trailing L0 segments considers **1** segment.

Remaining work for later milestones: equal-key boundary fan-out, resident memory
bounds for directory/segment maps, horizontal shard routing, and large-scale
latency/throughput benchmarks.
