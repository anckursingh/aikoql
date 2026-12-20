# SCALE-06 — deterministic consistent shard router & `ShardedDb`

SCALE-06 adds the horizontal partitioning foundation inside `aikoql-storage-v2`
([`shard.rs`](../../crates/storage/aikoql-v2/src/shard.rs)):

- **`ShardRouter`**: platform-independent FNV-1a 64-bit digest + jump consistent
  hashing (Lamping & Veach, 2014). Uniformly distributes `ObjectId` and generic
  byte keys across `N` shards while moving only `~1 / (N + 1)` of keys when a
  shard is added.
- **`ShardedDb`**: manages `N` isolated `Db` instances under
  `<root>/shard-0000` .. `<root>/shard-NNNN`.
  - `put_object` / `get_object` route by `ObjectId` to **1 of N** shards.
  - `put` / `get` / `delete` route by key to **1 of N** shards.
  - `get_many` groups keys per shard so each shard receives only the keys it owns.
  - `summary()` reports total/max per-shard resident directory bytes,
    segment-index bytes, segment counts, and routing dispatch counters.

Run the regression suite:

```text
cargo test -p aikoql-storage-v2 --test scale06_sharded_db
```

## Explicit Scope & Remaining Multi-Week Work
SCALE-06 implements **single-node** multi-shard partitioning with bounded
per-shard resident maps (`~1/N` per shard). It does **not** yet include:
- Distributed cross-node Raft / leader replication per shard
- Online resharding / live key migration between shard counts
- Distributed prefix/range scan k-way merge iterator across shards
- Large-scale multi-million/billion-object benchmark harness
