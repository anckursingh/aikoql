# SCALE-03 — route generic reads through L1 ranges

Before SCALE-03, `Db::get` and `Db::get_many` visited every segment in reverse
manifest order. The range and bloom checks avoided block reads but did not
avoid per-segment iteration. A compacted database with many L1 chunks still
paid work proportional to the total segment count for a point lookup.

The engine now records whether a manifest has a sorted L1 prefix followed by
L0 segments. Routing is enabled only when adjacent L1 ranges do not overlap
except at an equal-key boundary. On a read, L0 segments remain first in
newest-first order. Binary searches select the L1 range candidates; batch
reads union and deduplicate candidates for the unresolved keys. A manifest
with interleaved levels or wider overlaps keeps the original full scan. This
fallback preserves answers for older or unusual layouts.

The structural regression uses eight one-key L1 chunks. It measures eight
segments considered before the change, then one for a single-key read, two
for a two-key batch, and zero for a key in a gap. It also checks a newer L0
value and tombstone against L1, equal-key boundaries across multiple chunks,
and a routed read after reopen:

```text
cargo test -p aikoql-storage-v2 --test scale03_l1_routing
```

The result bounds point-read segment iteration by L0 count plus matching L1
range count in a routable manifest. A key shared across chunk boundaries can
still match several L1 chunks. L0 may still grow when compaction is disabled
or backlogged. This change does not add horizontal shards or make a
billion-object throughput claim.
