# SCALE-07..10 — scan merge, resharding, replica groups, and benchmark harness

This milestone completes the single-node architectural scalability suite inside
`aikoql-storage-v2`:

- **SCALE-07 (`ShardedDb::scan_prefix`)**: k-way min-heap merge iterator across
  all shards returning ascending lexicographic rows capped at `limit`.
- **SCALE-08 (`ShardedDb::reshard`)**: deterministic migration from `M` shards
  to `N` shards returning a `ReshardReport` (`total_keys_scanned`, `keys_moved`,
  `keys_kept_same_shard`).
- **SCALE-09 (`ShardReplicaGroup` in `shard_cluster.rs`)**: per-shard replica
  group with majority quorum ack (`replicas / 2 + 1`), fail-closed `NoQuorum`
  rejection, monotonic leader-epoch fencing (`StaleLeaderEpoch`), failover
  election, and follower log-replay catch-up.
- **SCALE-10 (`scale10_bench.rs`)**: reproducible 1-shard vs 8-shard benchmark
  reporting write/read ops/s, p50/p95/p99 latency (µs), total vs max per-shard
  resident directory bytes, and segment counts.

Run the entire suite:

```text
cargo test -p aikoql-storage-v2 --test scale01_lookup --test scale02_segment_index --test scale03_l1_routing --test scale04_l0_pruning --test scale05_object_fallback --test scale06_sharded_db --test scale07_08_scan_reshard --test scale09_replica_group --test scale10_bench -- --nocapture
```

## Remaining Production Infrastructure (Multi-Host)
- Networked Raft RPC / TLS transport connecting `ShardReplicaGroup` replicas
  across separate machines/AZs.
- Zero-downtime dual-write cutover coordinator wrapping `ShardedDb::reshard`.
- Dedicated billion-object hardware benchmark run (outside CI unit tests).
