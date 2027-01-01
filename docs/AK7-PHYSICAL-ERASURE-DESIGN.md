# AK-7: physical erasure of a record (design)

Status: **in progress.** Steps 1 (the kernel erase batch), 2 (the purge of a server's storage files) 3 (replication and the archive), 5 (the erasure ledger) and the index and memory-file part of 4 are done; open: the owner decisions under step 4. Follows `ASSESSMENT-CRM-AGENT-MEMORY.md` (AK-7, acceptance test 8) and the pinned known gap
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
| 7b | **Relationship-index rows** (one per edge, written separately, not deleted by the erase batch today) and **idempotency rows** (caller-supplied keys that still resolve to the erased koid) | the erase batch deletes both, found by koid, and no later write indexes an edge to an erased koid (unless a record is created again at it); no marker is left, so a replay of the key is a new write and never returns the erased koid. Another record's own stored relationship list keeps the bare koid (decided: an opaque id, not personal data; rewriting other owners' records would make versions they never wrote) | no relationship or idempotency key names the koid; a replay never returns the erased koid; a program name can be deployed again (conformance t10b-t10h) |
| 7c | Local `backup` tool outputs (a backup path, not the archive), the storage engine's own `archive/ARCHIVE-*.seg` tier (`Retention::Archive` compaction), rebootstrap leftovers (`.rejoin`, `.new`, `.old`), and **shared derived objects** (an entity linked from other records loses the reference, it is not erased) | the purge sweeps each; backups are listed in the ledger's reach and age out | canary absent from each location after the purge |
| 8 | Memory mirror files (`memory_dir`) | delete the mirror file of an erased memory | file absent |
| 9 | Audit chain and journal | hashes and koids only. Notes on the record's *earlier* events (`remember`, `update`) are in the hash chain too: restrict notes everywhere to a reason code, or chain a hash of the note and keep the text where it can be purged. **Decided for now:** an erase event stores no caller `note` (the field is dropped for `erase`, recorded as a fixed reason code), because it is free text that survives in the journal, WAL, replication log and archives (Codex review) | a canary passed as the note is absent from audit, WAL, replication log and archive |
| 10 | Server logs and traces | no request body is logged at info; verify | grep of the log |
| 11 | Archive (S3 or directory) | see the next section | see below |

Before relying on a byte search, **check that table files are not compressed or encrypted** in this build; if they are, decode the segments (or run the test with compression off), or the canary is
invisible even when it is still there.

For managed Markdown, the erase commit also stages a temporary locator with the KOID, owner, tenant, memory name and deletion sequence. An encrypted name keeps its field envelope. The locator carries no Markdown body or description text. The worker clears it after checking the file identity and synchronizing cleanup for the configured root. Physical purge reports completion after the acknowledgments and a compaction that removes the locator. Replicas with independent former-writer Markdown roots and exported copies require separate cleanup. The worker can remove a legacy multiline index entry when its description matches the recorded fingerprint. Ambiguous manually edited index text needs separate review.

An unmarked file at the erased memory's managed owner path keeps cleanup pending. Startup skips that path during automatic import while the obligation is outstanding. An operator must resolve the file before purge can report completion. Other handwritten notes can still be imported.

## Backups and restores: the erasure ledger

Old snapshots are not rewritten. Instead:

1. Erase and purge the live store, the standbys and the indexes, then take a **fresh snapshot** (so the newest archive has no copy); `archive-prune` removes older ones when the owner's retention allows.
2. Older backups age out inside the stated retention (the owner's number; recommended 30 days at most).
3. An **erasure ledger** (koids and the erase sequence only; payload hashes are not needed to re-apply an erase) is the durable source of truth and lives **outside the database snapshots**: a monotonic object next to the archive (and mirrored in the live store), append-only, that no
   prune removes. A restore or PITR to a point *before* an erase would have no ledger inside its own snapshot, so every restore path reads the external ledger and re-applies it **before the database serves**; if the ledger cannot be read, the restore refuses (fail closed). Every snapshot records the ledger's length and hash, and a restore refuses when the external ledger is shorter (a deleted or truncated ledger must not look like \"no erasures\"). (Codex and advisor reviews)
4. Crypto-erasure (a key per tenant or record, destroyed to erase) is the later upgrade; its key store must itself be physically purgeable.

### Change from the Codex review: no "erased" marker for idempotency keys

The review asked for a hash of each erased key, so a replay would answer "erased". Built and dropped (2026-12-02), because:
- natural keys (`deploy-program-{name}`, `deploy-document-{sha}`, `ingest-file:{path}`) would be blocked for good, and the scheduler's compaction erases every deleted record;
- it protects little: a client that still holds the data can resend it without a key;
- the hash of a guessable key proves the record existed, and nothing would ever purge it.

## Deletion time (the SLA formula)

The owner picks the numbers; the time from an erase until no copy of the bytes is left is the sum of:
- **the purge:** at most `AIKOQL_PURGE_MS` (default 1 s) until the next pass, plus the purge itself (a full compaction, ~13 ms/MB measured);
- **standbys:** the replication lag, then their own purge;
- **the archive:** the next archive snapshot after the purge (`--archive-snapshot-secs`), then the snapshots taken before it must be pruned: with `--archive-keep N`, N more snapshots;
- **older backups:** local `backup` directories and archive snapshots kept outside the server's retention age out only under the owner's own retention.

`purge_status` reports `purged_at_ms` so the purge part can be measured.

**Recommended settings (market practice; the defaults where noted):**
- purge interval 15 minutes (the default; `AIKOQL_PURGE_MS`);
- archive logs shipped continuously, snapshots daily (`--archive-snapshot-secs 86400`), plus the snapshot every purge takes;
- archive retention 30 days by age (`--archive-retention-days 30`: off by default in the open-source build because it deletes backups; the Cloud deployment sets it); managed databases quote retention in days (for example 1–35);
- the public statement this supports: **"Erased data is removed from live systems within 1 hour and from all backups within 30 days"**, inside GDPR's one-month response window (Art. 12(3)). The worst case for backups is the last snapshot before the purge plus the retention window, so the retention runs from the purge, not the request. Have counsel review the wording before customers rely on it.

## Interface

`forget` `erase` stays synchronous for reachability (the record is gone at once) and returns a `purge` id; the purge runs as a background job (flush, compaction, index removal, log truncation, mirror
file) and `purge_status` reports `pending`, `done` or `failed`. The time to `done` is what the deletion SLA quotes. A server stopped mid-purge resumes from the ledger on start.

## Order of work (each its own commit set, RED first)

0. Flip the pinned known-gap test to a failing acceptance test (the umbrella).
1. **Kernel erase batch first** (small, low risk, a live-store bug today): delete the relationship-index and idempotency rows, store no note; `get_by_idem` must stop resolving to an erased koid. **Done.** Then the ledger and the acceptance test (the pinned test turned around: erase, purge, snapshot, `archive-prune --keep 1`, the canary is nowhere under leader, standby, `.ckpt`, memory dir or archive).
2. WAL flush on erase, and the table-file purge with a drop-policy compaction (the risky one: seeded fuzz, the storage mutation harness, Codex adversarial review and an advisor review of the code). **Done**, simpler than planned: the default compaction already drops a value shadowed by a delete, so no drop policy is needed. The erase records its seq (`meta/erase_seq`, replicated); a background loop in the server sees an erase newer than its last purge (kept in memory, not replicated, so each node purges its own files; every start purges once when anything was ever erased, so a restart resumes and no stale marker can suppress a purge) and runs one flush plus a full compaction (`storage_purge`). Many erases cost one purge; `purge_status` reports it. A segment a running snapshot pinned through the merge is deleted once unpinned, and the purge is not done until then. Not covered, as no production path writes them: values under a non-zero replica id (a delete under another id does not shadow them) and the engine's `Retention::Archive` tier. Tests: `an_erased_record_leaves_no_bytes_in_the_leaders_storage_files`, the seeded `purge_fuzz`. Found for step 3: the retained replication log (`rlog/`) keeps the bytes, the archive's newest snapshot can predate the purge (a purge must trigger a fresh snapshot), and a restore replays the original write until its own purge runs.
3. Replication: purge marker, retained-log truncation, standby purge. **Done:** the replicated erase seq is the purge marker (a standby purges its own files when the erase reaches it); `release_log` also drops the newest retained file once all its frames are released, so no retained log keeps the record's frames after every consumer has them (a consumer further behind gets a gap and re-bootstraps from a snapshot); the archive takes a fresh snapshot after every purge, so once `archive-prune` has removed the older snapshots, neither the archive nor a restore from it holds the bytes. Snapshots older than the purge keep the bytes until pruned (the owner's retention). A leader that streams replication (`--replicate-listen`) with no standby ever connected releases nothing, so its retained log keeps the frames until a standby catches up (existing retention; a standby that never comes should be removed from the configuration). Tests: `an_erased_record_leaves_no_bytes_in_the_leader_the_archive_or_a_restore` (the former known-gap test, now the guarantee), `a_standby_purges_an_erased_record_from_its_own_files`, `releasing_every_frame_leaves_no_retained_log_file`.
4. Indexes and derived objects; mirror files; the audit-note rule. **Done for indexes and mirror files:** search drops an erased record and the timer index checkpoint holds none of it (the indexes already remove a deleted record; pinned by `an_erased_record_is_not_found_by_search_nor_kept_in_the_index_checkpoint`); erasing a memory's record (`forget` erase through the server) removes its Markdown file and its MEMORY.md line, so the next start's import cannot bring it back. **Derived objects (decided):** a `forget` erase also erases, as the caller, every record derived from it alone (`derived_from`, down the chain); a record with another live premise stays and only loses the edge. Erasing a document erases every object saved from it (pages, fragments, chunks, entities, facts) and its uploaded bytes and their derived files in `{db}.artifacts` unless another live document, in any tenant, has the same content. What the caller may not erase is listed (`not_erased`), never forced; the scheduler's compaction (which erases soft-deleted records) does not cascade; the kernel records an erased document's content hash on every erase path (`edoc/<sha>`) and each purge pass removes the uploads of recorded hashes that no live or soft-deleted document, in any tenant and whatever its access rules, still has; an upload in progress or a document access rules hide is never touched, and a sweep failure is retried at the next purge without holding the purge back. The saved objects of a soft-deleted document are the user's trash and stay until an explicit erase. **Notes on earlier events (decided):** an event now carries the SHA-256 of its note (`note_hash`, an appended codec field); the audit chain binds that hash (preimage tag 2) instead of the text, and the text lives in its own row (`kn/<seq>`). An erase deletes the note rows of the record's events, readers then show `[erased]`, and the chain still proves. Events written before keep their text in the chain and verify as before (a documented limit: erase the record and its old notes stay in the journal). **One-way storage format change:** an older binary cannot decode an event row with the new field (its decoder rejects trailing bytes), so upgrade standbys and offline verifiers before the leader, and do not downgrade to a binary without it once a noted write has been made. From this change on the event decoder ignores fields it does not know, so the next appended field is not one-way (stray trailing bytes are no longer refused at read time; the audit chain's hashes and the engine's block checksums still detect corruption); offline proofs report ABI version 2. Tests: conformance t10l, `notes_on_an_erased_records_earlier_writes_leave_every_file`.
5. Restore and PITR re-apply the ledger. **Done:** the archiver writes one object per erase (`erasures/{seq}-{koid}`, built from the kernel's tombstones, so an erase whose frames were released while the archive was away is still listed) before it ships any frame past it; `prune` never touches it. Every snapshot records the ledger's length and hash (`LEDGER`). `pitr` and `drill` (`archive::restore`) refuse when the ledger cannot be read or is shorter than, or different from, what the newest snapshot recorded, and leave no target directory, or retain an external restore lock if partial rows exist; otherwise they write `ERASURES.pending` into the restored store, and the next start erases those records before it serves (the start-up purge then removes their bytes). Test: `a_restore_to_before_an_erase_erases_it_again_and_a_cut_ledger_is_refused`. Local backups: restoring one with the offline `aikoql restore` CLI erases again every record the live store had erased, collected before it is replaced; the backup directories themselves keep the bytes until the owner's retention removes them. An erase that never reached the archive is lost with the other unshipped writes (the archive's RPO).

An archive restore holds an external `<target>.restore-lock` until it has written and synced
`ERASURES.pending`. Server startup refuses a target with that lock, including after a crash
between database materialization and the pending sidecar. A serving standby cannot replay pending
erasures while fenced, so it refuses startup if the sidecar exists. Resume recovery as a writable
leader before starting the standby. The lock and its parent are synced before materialization,
and the shared server/CLI opener checks the same canonical target, including through a symlink.
If an error leaves a nonempty target, the lock remains for operator inspection; restore cleanup
does not delete files a concurrently starting server may have claimed.

## Bulk erases

`scheduler/src/compaction.rs` also calls `ForgetMode::Erase`. If a TTL or decay job erases in bulk, a flush and a full compaction per erase costs the whole store every time: purges are batched per window and the deletion SLA quotes the window. To find out what drives it before step 2.

## Risks

- A compaction that drops by koid can drop other keys: the policy must match only the erased koid's exact key families (listed once, in one place, with a test that every key family of a koid is covered).
- Time-travel (`AS_OF`) reads of an erased record must answer "erased", not an old value.
- A purge that fails must leave the record unreachable and report `failed`, never half-purged state served as complete.
