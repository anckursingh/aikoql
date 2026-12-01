# AK-7: physical erasure of a record (design)

Status: **design for review, no code yet.** Follows `ASSESSMENT-CRM-AGENT-MEMORY.md` (AK-7, acceptance test 8) and the pinned known gap
`an_erased_record_is_unreachable_but_its_bytes_stay_in_the_wal_known_gap` (`tests/replication_failover.rs`).

## Today

`forget` with mode `erase` (`kernel.rs`, `ForgetMode::Erase`) writes one batch: a hash-only tombstone and an audit event (hash and note only), and deletes the head, the type-index entry
and every version key. The record is unreachable in the live store and in a restore. The original bytes are **not** gone: they sit in the write-ahead log until a memtable flush rotates it
(a small store never flushes), in any table file written before the erase, in the retained replication log, in every archive snapshot, in each standby, and in derived data.

## Goal and non-goals

**Goal:** within a stated time after an erase, the record's bytes are absent from the leader, every standby, the indexes, the memory mirror and logs, and from every *new* archive snapshot; older
backups age out within their retention; and no restore brings the record back.
**Non-goals now:** rewriting old archive snapshots in place; per-tenant encryption keys (the later upgrade, below); erasing a field inside a record.

## Where the bytes can be, and the step that removes each

| # | Place | Removal | Test |
|---|---|---|---|
| 1 | Memtable and WAL | after the erase batch, flush: the memtable becomes a table file and the WAL file rotates and is deleted | canary absent from every `WAL-*.log` |
| 2 | Table files written before the erase | a compaction over the segments that held the koid's keys, with a retention policy that **drops every key of the erased koid** (head, versions, type index, derived rows) instead of keeping shadowed values. Today `compact()` keeps all | canary absent from every `*.seg` after the purge; other keys unchanged (seeded fuzz, the storage mutation harness) |
| 3 | The retained replication log (`retain_log`) | truncate the log up to the flush point once every standby has it, or cut the erased records out | canary absent from the log; a standby that was behind still catches up (re-bootstrap if the log was cut) |
| 4 | Standbys | the purge is a replicated operation: the erase event carries a purge marker; a standby runs the same flush and compaction when it applies it | canary absent from the standby's directory after it caught up |
| 5 | Vector index (HNSW) and its shipped checkpoint (`.ckpt`) | remove the node and rebuild or re-checkpoint; delete older checkpoints | no vector row for the koid; canary absent from `.ckpt` (bytes cannot show an embedding: check the id) |
| 6 | Text index (tantivy stored fields) | delete by term and force a merge | search finds nothing; canary absent from the index files |
| 7 | Derived objects (entities, links, summaries made from the record) | the erase lists them (by provenance) and erases them in the same job | none refers to the koid |
| 7b | **Relationship-index rows** (one per edge, written separately, not deleted by the erase batch today) and **idempotency rows** (caller-supplied keys that still resolve to the erased koid) | the erase batch deletes both, found by koid; a retry of the original idempotent write after an erase must create nothing and answer "erased" | no relationship or idempotency key names the koid; a replayed idempotency key does not resurrect it (Codex review) |
| 8 | Memory mirror files (`memory_dir`) | delete the mirror file of an erased memory | file absent |
| 9 | Audit chain and journal | hashes and koids only. **Decided:** an erase event stores no caller `note` (the field is dropped for `erase`, recorded as a fixed reason code), because it is free text that survives in the journal, WAL, replication log and archives (Codex review) | a canary passed as the note is absent from audit, WAL, replication log and archive |
| 10 | Server logs and traces | no request body is logged at info; verify | grep of the log |
| 11 | Archive (S3 or directory) | see the next section | see below |

Before relying on a byte search, **check that table files are not compressed or encrypted** in this build; if they are, decode the segments (or run the test with compression off), or the canary is
invisible even when it is still there.

## Backups and restores: the erasure ledger

Old snapshots are not rewritten. Instead:

1. Erase and purge the live store, the standbys and the indexes, then take a **fresh snapshot** (so the newest archive has no copy); `archive-prune` removes older ones when the owner's retention allows.
2. Older backups age out inside the stated retention (the owner's number; recommended 30 days at most).
3. An **erasure ledger** (koids and hashes only, never content) is the durable source of truth and lives **outside the database snapshots**: a monotonic object next to the archive (and mirrored in the live store), append-only, that no
   prune removes. A restore or PITR to a point *before* an erase would have no ledger inside its own snapshot, so every restore path reads the external ledger and re-applies it **before the database serves**; if the ledger cannot be read, the restore refuses (fail closed). (Codex review)
4. Crypto-erasure (a key per tenant or record, destroyed to erase) is the later upgrade; its key store must itself be physically purgeable.

## Interface

`forget` `erase` stays synchronous for reachability (the record is gone at once) and returns a `purge` id; the purge runs as a background job (flush, compaction, index removal, log truncation, mirror
file) and `purge_status` reports `pending`, `done` or `failed`. The time to `done` is what the deletion SLA quotes. A server stopped mid-purge resumes from the ledger on start.

## Order of work (each its own commit set, RED first)

1. Ledger and the acceptance test (the pinned test turned around: erase, purge, snapshot, `archive-prune --keep 1`, the canary is nowhere under leader, standby, `.ckpt`, memory dir or archive).
2. WAL flush on erase, and the table-file purge with a drop-policy compaction (the risky one: seeded fuzz, the storage mutation harness, Codex adversarial review and an advisor review of the code).
3. Replication: purge marker, retained-log truncation, standby purge.
4. Indexes and derived objects; mirror files; the audit-note rule.
5. Restore and PITR re-apply the ledger.

## Risks

- A compaction that drops by koid can drop other keys: the policy must match only the erased koid's exact key families (listed once, in one place, with a test that every key family of a koid is covered).
- Time-travel (`AS_OF`) reads of an erased record must answer "erased", not an old value.
- A purge that fails must leave the record unreachable and report `failed`, never half-purged state served as complete.
