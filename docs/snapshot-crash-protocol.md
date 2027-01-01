# Engine-native snapshot — crash protocol

The contract behind `Db::snapshot_to` / `restore_from`
(crates/storage/aikoql-v2/src/snapshot.rs). Grep-pinned by
snapshot_redesign.rs (snp000). Two protocol generations are documented:
the shipped P3-M3 protocol and the M33 redesign. The RED tests for M33
cite the sections below.

Public CLI, REST/MCP and shell backups reserve a new destination directory
atomically before calling `snapshot_to`. The first backup in a second uses
`<db>.backup.<seconds>`; another backup in that second receives a numeric
suffix. An explicit shell backup destination must be new. The engine accepts
an already-created empty directory so the reserving caller owns the snapshot
path throughout copy and marker publication.

## Old protocol (P3-M3, PR6-007 matrix)

`snapshot_to` held the state READ lock and the wal mutex across the
whole capture → copy → verify → marker span. Writers blocked for the
snapshot's entire duration. The matrix pinned:

- kill mid-copy → unmarked dir, restore refuses (sfm005)
- kill after the marker commit → restorable (sfm006)
- torn WAL tail → only the torn-safe prefix rides along (sfm007)
- interleaved write/flush/checkpoint/compaction land only after the
  snapshot completes (sfm001–004, 003b)

## New protocol (M33 — the pin)

**Capture + arm** (one state WRITE lock): read CURRENT → generation G,
enumerate the pinned file set (CURRENT, MANIFEST-G, the segments it
references, every identity/replica/placement/checkpoint log ≤ G, the
WAL), and — under the wal mutex, state → wal order like commit_group —
validate + copy the WAL's torn-safe prefix (streamed, bounded memory).
The WAL copy must ride the SAME hold as the generation read: the WAL is
the one mutable file (the committer appends without the state lock,
every flush truncates it), and a flush landing between the two would
strand its rows in neither the ≤ G file set nor the captured prefix.
The pin inserts come last in the hold, so no error path can leak a
pin. This hold — a small WAL copy, bounded because every flush
truncates — is the snapshot's whole writer-blocking span.

**Bulk copy + verify + marker — no locks held.** The files ≤ G are
immutable under the publication protocol (every publish is a staged
rename, never an in-place edit), and both deletion surfaces —
`prune_deltas_before` and the segment deletion in the flush/compact
path — skip pinned names from the arm until the disarm. CURRENT is
mutable (rewritten by every checkpoint): the snapshot SYNTHESIZES its
bytes from G instead of re-reading the live file, so a concurrent
checkpoint can never tear the snapshot's CURRENT away from its
MANIFEST (the "mix" is impossible by construction). The WAL was
already copied in the capture hold.

**Disarm the pin** (state WRITE lock), on success and on every error
path (a guard's Drop). A leaked pin is a slow disk leak — files the
pin protects would never be pruned.

**Writers during the snapshot**: a put lands while the bulk copy is in
flight; its WAL frame is beyond the captured prefix, so the snapshot
keeps the P3-M3 semantics — the write is invisible to it and visible
to the live db immediately.

## Failure windows (new protocol)

- **Kill mid-copy**: the marker is published last, so a kill leaves an
  unmarked dir — inert, restore refuses (sfm005 semantics). The pin is
  in-memory and dies with the process; any files it protected remain as
  harmless leftovers (the same tolerated class as the existing
  deletion-failure leftovers).
- **Kill after the marker commit**: restorable (sfm006 semantics,
  unchanged).
- **Checkpoint during the copy**: lands while the snapshot is in
  flight; publishes CHECKPOINT-G and prunes every unpinned log ≤ G.
  Pinned files survive for the snapshot's copy; the snapshot dir holds
  only files ≤ G (never a mix).
- **Compaction during the copy**: merges and deletes live segments
  except the pinned ones (the skipped deletions stay as harmless
  leftovers — the tolerated class); the snapshot's copies complete and
  restore byte-exact.
- **Crash of the LIVE db during a snapshot**: the snapshot dir is a
  separate directory; the live db's own recovery is the
  checkpoint/compaction crash protocol, unchanged by the pin (the pin
  has no durable form).
- **Snapshot error mid-copy** (Io on a file, verify mismatch): the pin
  disarms via the guard; a partial snapshot dir is unmarked and inert.

## Native restore publication

A native restore copies the snapshot into a private sibling directory.
It syncs each file, checks its size and checksum against the marker, and
validates the manifest and WAL by opening the staged image. It also checks
each segment data block's checksum with a fixed-size buffer. A WAL that
would be truncated by recovery makes the restore fail before publication.
The staged CURRENT carries the snapshot's writer version throughout.

After validation, restore closes its staging database and publishes the
directory with a no-replace rename. On Unix it syncs the staged directory
and the destination's parent chain through the first existing ancestor.
On Windows it uses a write-through move. Native restore and archive
restore require a destination that does not exist. To use an empty
directory you created, remove it yourself before invoking restore or
choose a new path inside it. The published directory uses the staging
directory's permissions, including owner-only access on Unix.

Interruption before publication leaves the destination absent or unchanged.
It can leave a private staging directory beside it. Reopening checks the
published directory and lock identities and verifies the files against
the staged CURRENT and snapshot checksums. The returned database uses the
state recovered in staging and the verified WAL and segment handles.
Before returning, it checks that the active WAL pathname still identifies
the verified writable handle.
Reopening performs no startup repairs. A failure syncing the parent or
reopening leaves the published files in place. A database opener can
acquire the published image once it is visible.
