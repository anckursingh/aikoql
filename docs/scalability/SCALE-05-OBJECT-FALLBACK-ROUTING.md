# SCALE-05 — route `Db::get_object` fallback lookups

Before SCALE-05, when `Db::get_object` missed its direct placement anchor (for
example, a missing key on a valid object or a moved replica), it linearly probed
every segment in `segments` with `get_by_rid(key, rid)`. In the 8-segment
SCALE-01 fixture, a missing key triggered 8 fallback segment probes.

SCALE-05 applies the same routing as `Db::get`:
- When the manifest has a sorted, non-overlapping L1 prefix (`l1_routed_prefix`),
  binary-searches L1 via `l1_candidate_bounds`.
- Filters L0 (and non-routable manifests) with `key_in_segment(seg, key)`.
- Preserves strict newest-first order and tombstone semantics.

Run all scalability structural regressions:

```text
cargo test -p aikoql-storage-v2 --test scale01_lookup --test scale02_segment_index --test scale03_l1_routing --test scale04_l0_pruning --test scale05_object_fallback
```

Measured structural deltas:
- SCALE-01 `get_object(newest, b"missing")`: fallback probes **8 → 0**.
- `scale05_object_fallback`: gap key probes **0** segments; key in another
  object's disjoint range probes **1** segment instead of all 6–8.
