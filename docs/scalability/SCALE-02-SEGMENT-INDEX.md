# SCALE-02 — direct segment-ID lookup

`Db::get_object` previously located a placement's segment by scanning every
manifest record until its ID matched. SCALE-01 measured eight comparisons in
an eight-segment fixture. SCALE-02 stores a segment ID → reader-vector position
table in `State`, so that lookup performs one hash-table probe and zero linear
comparisons. The reader vector remains an `Arc`; the state read guard is
released before disk access.

The table is built from the manifest at open, extended when a flush attaches
new readers, and rebuilt when compaction replaces the reader vector. Each
update happens under the same state publication lock as the vector update.
It is a resident index only: the manifest, placement log, and segment files
remain the durable source of truth. Restart reconstructs the table. The table
uses memory proportional to the number of segments, so compaction policy and
segment sizing still matter at billion-object scale.

Run the structural regression:

```text
cargo test -p aikoql-storage-v2 --test scale02_segment_index --test scale01_lookup
```

The test checks direct reads of objects in both the oldest and newest
segments after flush, reopen, and compaction. Each read must answer correctly
with zero segment-ID comparisons and no fallback probes. The generic byte-key
read still considers eight segments in the SCALE-01 fixture; that read path
needs a separate routing change. This milestone makes no latency or
billion-object throughput claim.

`ObjectLookupStats.segment_index_lookups` counts the live table probe: one per
placed-object read in this test. `segment_id_checks` remains as a historical
linear-work counter and stays zero with this path. The test also prints the
segment table's capacity-based resident-byte estimate separately from the
identity, replica, and placement directory estimate. Neither estimate includes
allocator overhead.
