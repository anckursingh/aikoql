//! SE2-M2/M6 — Db: WAL → memtable → flush → segment (design §7–§10, §19).
//!
//! Commit pipeline (the KSE-13 120a order, ported): assign seq → append
//! WAL frame → durability boundary → apply memtable → ack. One frame =
//! one batch = one sequence number.
//!
//! Durability modes (§7): Sync is the default and fsyncs every batch;
//! Async skips the durability boundary. GroupCommit (SE2-M6) runs a
//! committer thread: batches submitted through `Db::writer()` handles
//! queue up and commit as groups — one fsync per group, bounded by
//! max_batch_ops / max_batch_bytes / max_wait_duration — applied and
//! acked in submission order (ack only after apply, so acked == durable
//! AND visible). Sync mode remains the correctness baseline: its WAL
//! bytes are what group commit must reproduce exactly. No mode may
//! silently downgrade — Sync is the Default.
//!
//! One-writer policy (§19): `LOCK` holds an OS file lock for the database
//! lifetime; a second open fails closed (FormatError::Locked).
//!
//! Flush is synchronous in M2 — deterministic correctness over lock-free
//! sophistication, the doc's own call. rotate() makes the active memtable
//! immutable (reads keep seeing it); flush() publishes each immutable as a
//! segment. Publication order makes every crash window recoverable:
//! segment files → manifest → CURRENT → WAL truncate. A crash before the
//! manifest leaves orphan segments plus the full WAL (replay recovers);
//! before CURRENT the old pair is consistent; after CURRENT the replay of
//! the not-yet-truncated WAL is idempotent (same (key, seq) → same value).
//!
//! Drop does NOT flush — recovery is the WAL's job.

use crate::cache::{BlockCache, CacheStats};
use crate::checkpoint::{
    checkpoint_path, directory_log_bytes, load_newest, prune_deltas_before,
    validate_delta_coverage, DirectoryCheckpoint,
};
use crate::compaction::{merge, CompactStats, KeepAll, RetentionPolicy};
use crate::format::{
    chain_extend, crash_park, publish_atomic, validate_manifest, verify_pair, Current, FormatError,
    Manifest, SegmentRecord, FORMAT_VERSION, TEMPORAL_WRITER_VERSION,
};
use crate::identity::directory::{
    identity_log_path, load_identity_logs, load_replica_logs, orphan_identity_logs,
    orphan_replica_logs, replica_log_path, IdentityLog, IdentityRecord, IdentityResolver,
    LocalIdentityDirectory, ReplicaLog, ReplicaRecord,
};
use crate::identity::topology::{LocalReplicaDirectory, ReplicaDirectory};
use crate::identity::{LogicalId, NodeId, ObjectId, ReplicaId, LOCAL_NODE_ID};
use crate::memtable::Memtable;
use crate::placement::directory::{
    load_placement_logs, merge_placement, orphan_placement_logs, orphan_placement_max_generation,
    placement_log_path, validate_segment_location, PhysicalLocation, Placement, PlacementLog,
    PlacementRecord,
};
use crate::placement::{BlockId, SegmentId};
use crate::segment::{
    SegmentAttach, SegmentEntry, SegmentReader, SegmentWriter, FLAG_DELETE, FLAG_PUT,
};
use crate::snapshot::{verify_open_snapshot_file, SnapshotFile};
use crate::stats::{
    record_latency_us, ControlStats, DbStats, ObjectLookupStats, ReadPathStats, ReadTraceRecord,
    SegmentStats, Stats, WriteStats,
};
use crate::wal::{encode_frame, frame_version, replay_frames, replay_reader, Op, WalFrame};
use aikoql_kernel::knowledge::kom::sha256;
use aikoql_kernel::storage::store::TEMPORAL_POSTING_PREFIXES;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const LOCK_FILE: &str = "LOCK";
pub const WAL_FILE: &str = "WAL-000001.log";
/// MRFC-0080 R1 — the replication log archive: `rlog/<first seq>.wal`
/// files holding the frames a flush truncated from the WAL.
pub const RLOG_DIR: &str = "rlog";

/// One scan row — a key and its current value.
pub type ScanRow = (Vec<u8>, Vec<u8>);

const DEFAULT_MEMTABLE_BYTES: usize = 64 * 1024 * 1024;
/// SE2-M9 — 16 KiB: v2 point lookups decode ≤16 entries of their block, so
/// the per-read cost scales with block size (~6 µs/KiB measured); 64 KiB
/// blocks cost the warm read path 4× the decode work of 16 KiB ones.
const DEFAULT_BLOCK_TARGET: usize = 16 * 1024;
const DEFAULT_GROUP_BATCH_OPS: usize = 4096;
const DEFAULT_GROUP_BATCH_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// P3-M8 — the default hard bound (256 MiB): a write waits for an
/// in-flight merge only once the L0 backlog passes this; below it the
/// compactor is fire-and-forget.
const DEFAULT_BACKLOG_HARD_BOUND_BYTES: u64 = 256 * 1024 * 1024;

/// SE2-M10 — at least this many L0 segments triggers a KeepAll compaction
/// on the write path (steady state: one L1 + the active L0).
const DEFAULT_L0_COMPACT_TRIGGER: usize = 4;
/// SE2-M16 — a KeepAll merge rewrites the whole accumulated dataset, so a
/// monotonically growing bulk seed pays it quadratically; the size tier
/// skips the merge while L0 is not yet this fraction of L1 (L0 bytes >=
/// L1 bytes / ratio; L1 empty always merges; 0 restores count-only M10).
const DEFAULT_L0_TIER_RATIO: usize = 1;
/// SE2-M20 — compaction merge chunk cap in estimated entry bytes: a merge
/// publishes its output as a sequence of ~this-size segments instead of
/// buffering the whole merged dataset in one writer (the DS-PERF-L RSS
/// amplification). 0 = one unbounded segment (the pre-M20 shape). Small
/// datasets produce one chunk either way — every pre-M20 pin holds at the
/// 64 MiB default.
const DEFAULT_MERGE_CHUNK_BYTES: usize = 64 * 1024 * 1024;
/// SE2-M40 — directory checkpoint trigger: once the identity/replica/
/// placement delta logs accumulated since the last checkpoint reach this
/// many bytes, the flush/compact that crossed the line publishes a
/// checkpoint of the live directories and prunes the subsumed history
/// (review P0-1: recovery ≈ checkpoint + recent deltas, never the full
/// metadata history). 0 disables checkpoints (full replay forever — the
/// tests' pinned regime). 16 MiB keeps recovery's replay tail under
/// ~16 MiB at any scale while the measured 100K-object directory history
/// (14.7 MB, SE2-M39) stays below the trigger — existing pins hold.
const DEFAULT_CHECKPOINT_BYTES: usize = 16 * 1024 * 1024;
/// P4-M5 — the per-request read trace keeps at most this many records;
/// once full, new records are dropped (sampling is for operators, not
/// correctness — a ring would just evict the samples you asked for).
const MAX_TRACE_RECORDS: usize = 65_536;

pub fn manifest_path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("MANIFEST-{generation:06}"))
}

pub use crate::segment::segment_path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DurabilityMode {
    #[default]
    Sync,
    GroupCommit,
    Async,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub dir: PathBuf,
    pub memtable_bytes: usize,
    pub block_target: usize,
    pub durability: DurabilityMode,
    /// Group commit caps (SE2-M6): a group never exceeds these (a single
    /// batch larger than a cap commits alone) and waits at most
    /// `max_wait_duration` for company — ZERO commits as soon as the
    /// queue has what it has. SE2-M13 — the default stays ZERO: under the
    /// blocking ack (in-flight = 1 per writer), the window is dead time —
    /// coalescing comes from concurrent submitters, not from waiting (the
    /// M6 wait=5ms arm measured ~5 ms window tax per group for zero extra
    /// coalescing). Upgrade path, if a workload ever needs window-filling:
    /// a non-blocking submit API.
    pub max_batch_ops: usize,
    pub max_batch_bytes: usize,
    pub max_wait_duration: Duration,
    /// SE2-M7 — block cache cap in raw block bytes (SE2-M9); 0 disables.
    /// The cache only skips repeat block reads — it can never change an
    /// answer (pinned by `cache_never_changes_answers`).
    pub cache_bytes: usize,
    /// SE2-M10 — L0 compaction trigger: a write path that leaves this many
    /// L0 segments compacts them (KeepAll) into one L1. 0 disables. An
    /// explicit flush() is the caller's checkpoint and never triggers.
    pub l0_compact_trigger: usize,
    /// SE2-M16 — size tier above the count floor: the merge only fires once
    /// L0's bytes are at least L1's bytes divided by this ratio (1 = the
    /// L0 pile is as big as L1). 0 disables the size gate (M10
    /// count-only). With uniform flushes F and trigger 4, merges land at
    /// flushes 4, 8, 16, 32… instead of every 4th — the bulk-seed write
    /// amplification drops from quadratic to ~O(n log n).
    pub l0_tier_ratio: usize,
    /// P3-M8 — true (default) moves auto-triggered merges off the write
    /// path onto a compactor thread: the triggering write returns without
    /// waiting, and `compact()` stays synchronous (explicit request).
    /// false restores the pre-M8 inline path — deterministic tests pin
    /// their merge windows against it.
    pub compact_background: bool,
    /// P3-M8 — hard-bound backpressure: when a write arrives while a
    /// merge is already in flight AND the L0 backlog exceeds this many
    /// bytes, the write blocks until the compactor drains it. 0 disables
    /// the block (kicks stay fire-and-forget). A failed merge always
    /// clears the block, so the write path can never deadlock behind a
    /// doomed merge.
    pub backlog_hard_bound_bytes: u64,
    /// SE2-M20 — compaction merge chunk cap in estimated entry bytes: a
    /// merge publishes its output as a sequence of ~this-size segments
    /// (one manifest record each) so compaction memory is bounded by the
    /// cap instead of the whole merged dataset. 0 = one unbounded segment
    /// (the pre-M20 shape).
    pub merge_chunk_bytes: usize,
    /// SE2-M40 — directory checkpoint trigger in accumulated delta-log
    /// bytes (see DEFAULT_CHECKPOINT_BYTES). 0 disables checkpoints.
    pub checkpoint_bytes: usize,
    /// P4-M5 — read trace sampling rate: one record every Nth read request
    /// (get/get_many), 1 = every request. 0 (the default) disables the
    /// trace entirely — the read path then never snapshots, never locks.
    pub trace_every: u64,
    /// PR6-R2-003 test hook — fail the NEXT Sync-path WAL append of this
    /// db once (consumed on use, never armed by production code; the
    /// per-db flag keeps it out of the process-wide env, which parallel
    /// tests would race on). Lets a test observe an unacknowledged
    /// reservation across a restart.
    pub wal_fail_next: bool,
    /// Test hook like `wal_fail_next`, for the fsync: fail the NEXT Sync-path
    /// WAL sync once (the frame was written; the sync reports an error).
    pub wal_sync_fail_next: bool,
    /// MRFC-0080 R1 — keep the frames each flush truncates from the WAL in
    /// `rlog/` so followers can catch up (`log_since`); the leader drops
    /// them with `release_log`. Off by default: a lone node pays nothing.
    pub retain_log: bool,
}

impl Config {
    pub fn new(dir: PathBuf) -> Self {
        Config {
            dir,
            memtable_bytes: DEFAULT_MEMTABLE_BYTES,
            block_target: DEFAULT_BLOCK_TARGET,
            durability: DurabilityMode::default(),
            max_batch_ops: DEFAULT_GROUP_BATCH_OPS,
            max_batch_bytes: DEFAULT_GROUP_BATCH_BYTES,
            max_wait_duration: Duration::ZERO,
            cache_bytes: DEFAULT_CACHE_BYTES,
            l0_compact_trigger: DEFAULT_L0_COMPACT_TRIGGER,
            l0_tier_ratio: DEFAULT_L0_TIER_RATIO,
            compact_background: true,
            backlog_hard_bound_bytes: DEFAULT_BACKLOG_HARD_BOUND_BYTES,
            merge_chunk_bytes: DEFAULT_MERGE_CHUNK_BYTES,
            checkpoint_bytes: DEFAULT_CHECKPOINT_BYTES,
            trace_every: 0,
            wal_fail_next: false,
            wal_sync_fail_next: false,
            retain_log: false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct State {
    current_version: u16,
    active: Memtable,
    /// Shared with a running flush: a flushed memtable stays here, readable, until phase C attaches its segment and
    /// drops it in the same lock (a read never falls between the two).
    immutables: Vec<Arc<Memtable>>,
    /// Set when a flush failed in phase C, after it began changing the state (pending identity records taken,
    /// segment records appended): a retry of the same memtables could drop or duplicate them, so no flush runs
    /// again until the store is reopened, which rebuilds from the WAL (never truncated past an unpublished flush).
    flush_broken: Option<String>,
    /// Manifest order, oldest first. SE2-M10 — arc-vectored: a get clones
    /// the whole vec under the read guard and probes lock-free, so a cold
    /// disk read never holds the state lock (the W8 write-stall). Readers
    /// that cloned the vec keep their segment set alive across a flush or
    /// compaction — snapshot semantics by construction.
    segments: Arc<Vec<Arc<SegmentReader>>>,
    segment_records: Vec<SegmentRecord>,
    /// Segment ID → position in `segments`, updated in the same publication
    /// lock as the reader vector. Direct object reads avoid an O(segments) scan.
    segment_positions: HashMap<u64, usize>,
    /// Validated sorted L1 prefix length. None keeps the legacy full scan
    /// for a manifest whose levels or key ranges cannot be routed safely.
    l1_routed_prefix: Option<usize>,
    /// P5-M40 — the authoritative L0/L1 backlog (updated at open/flush/
    /// compaction; the write trigger reads these in O(1) instead of
    /// rescanning segment_records). Parity with the scan_l0 debug
    /// validator is pinned by lba002 after every structural change.
    l0_count: usize,
    l0_bytes: u64,
    l1_bytes: u64,
    /// pub(crate): a snapshot reads it inside its capture hold (R6).
    pub(crate) next_seq: u64,
    next_segment_id: u64,
    generation: u64,
    /// SE2-M30 — identity/replica directories (spec §8.1/§8.2): the
    /// ObjectId → LogicalId and LogicalId → ReplicaId maps (rebuilt at
    /// open from the delta logs + the active WAL; every create applies
    /// before its ack), the pending delta records the next flush
    /// publishes in its publication window, and the monotonic allocators.
    /// PR6-R2-003 — the reuse contract, stated exactly: an ACKNOWLEDGED
    /// id is durable (its reservation rode the acked frame) and is never
    /// reused — recovery re-derives the allocator past every durable
    /// reservation. An UNACKNOWLEDGED reservation (the WAL append failed,
    /// Err returned) was never observed by anyone and may be recycled
    /// after a restart. The pins: tests/pr6_r2_003_reservation.rs.
    identity: HashMap<ObjectId, LogicalId>,
    replicas: HashMap<LogicalId, ReplicaId>,
    pending_identity: Vec<IdentityRecord>,
    pending_replicas: Vec<ReplicaRecord>,
    next_logical_id: u64,
    next_replica_id: u64,
    /// SE2-M32 — the placement directory (spec §34): ReplicaId →
    /// Placement, rebuilt at open from the delta logs + the active WAL.
    /// Every create applies Memtable placement before its ack (§14) — its
    /// generation rides the WAL op, so replay reproduces the exact record
    /// and the PL-005 gate stays one rule. Pending deltas publish in the
    /// flush window; the generation allocator never decreases (stale
    /// records are ignored, so map generations only grow).
    placements: HashMap<ReplicaId, Placement>,
    pending_placements: Vec<PlacementRecord>,
    next_placement_generation: u64,
    /// SE2-M40 — directory delta-log bytes published since the last
    /// checkpoint (seeded at open from the logs after the newest
    /// checkpoint, incremented per published log). The flush/compact that
    /// crosses `Config::checkpoint_bytes` publishes a checkpoint and
    /// prunes the subsumed history.
    bytes_since_checkpoint: u64,
    /// PR6-002 — per-family applied floors: the newest delta-log generation
    /// each family published (0 = none). The next manifest records them.
    identity_floor: u64,
    replica_floor: u64,
    placement_floor: u64,
    /// PR6-R2-002 — per-family publication chains: the running
    /// `chain_extend` fold, extended at every publish, seeded at open from
    /// the manifest. The checkpoint snapshots them; the coverage validator
    /// re-folds the surviving post-checkpoint delta files against them, so
    /// no historical manifest is part of the recovery contract.
    identity_chain: u64,
    replica_chain: u64,
    placement_chain: u64,
    /// P5-M33 — snapshot pins: file names (relative to the db dir) a
    /// running snapshot has captured. Both deletion surfaces — the
    /// checkpoint prune and the compaction segment deletion — skip pinned
    /// names, so the snapshot's lock-free bulk copy can never race a
    /// prune. Armed and disarmed under the state write lock; in-memory
    /// only — a kill mid-snapshot leaves the files as harmless leftovers
    /// (the tolerated deletion-failure class).
    pub(crate) snapshot_pins: HashSet<String>,
    /// AK-7 — obsolete segments a compaction kept because a snapshot pinned them; `remove_pin_skipped` deletes them once
    /// unpinned (their ids were live, so a later flush never reuses them). In-memory: a restart leaves them as orphans.
    pub(crate) pin_skipped: Vec<PathBuf>,
}

/// One queued batch waiting on its group: the ops plus the ack channel
/// (a fresh one-slot channel per batch — std has no oneshot).
type Batch = (Vec<Op>, mpsc::SyncSender<Result<u64, FormatError>>);

/// P3-M8 — the write path ↔ compactor handshake. `pending` = a kick was
/// delivered (a merge is in flight or about to run); the compactor clears
/// it and notifies when it drains (or fails). `kick` sets it and returns
/// whether a merge was ALREADY in flight when this write arrived — that
/// bit is the backpressure gate's "already behind" test. No lost
/// wakeups: the predicate flips under the mutex and every notify follows
/// a flip.
struct CompactorSignal {
    pending: Mutex<bool>,
    cv: Condvar,
    shutdown: AtomicBool,
}

impl CompactorSignal {
    fn new() -> Arc<Self> {
        Arc::new(CompactorSignal {
            pending: Mutex::new(false),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
        })
    }

    /// Arm a kick. Returns true when a merge was already pending — the
    /// caller then applies the hard-bound block.
    fn kick(&self) -> bool {
        let mut pending = self.pending.lock().unwrap();
        let already = *pending;
        *pending = true;
        self.cv.notify_one();
        already
    }

    /// Block until the compactor drains (or shutdown). The compactor
    /// clears `pending` on success AND on failure — the write path can
    /// never wait forever behind a doomed merge.
    fn wait_idle(&self) {
        let mut pending = self.pending.lock().unwrap();
        while *pending && !self.shutdown.load(Ordering::SeqCst) {
            pending = self.cv.wait(pending).unwrap();
        }
    }

    /// The compactor side: wait for a kick, or report shutdown.
    fn wait_kick(&self) -> bool {
        let mut pending = self.pending.lock().unwrap();
        while !*pending && !self.shutdown.load(Ordering::SeqCst) {
            pending = self.cv.wait(pending).unwrap();
        }
        !self.shutdown.load(Ordering::SeqCst)
    }

    fn clear_pending(&self) {
        *self.pending.lock().unwrap() = false;
        self.cv.notify_all();
    }

    /// Drop-side: release every waiter and wake the compactor so its join
    /// terminates.
    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.clear_pending();
    }
}

/// MRFC-0080 R4b — runs after each client write commits, outside every
/// lock; an error fails the write (it is committed locally, not acked).
pub type CommitGate = Box<dyn Fn(u64) -> Result<(), String> + Send + Sync>;

pub struct Db {
    pub(crate) config: Config,
    /// Held forever — the OS lock (dropping the file releases it).
    _lock: File,
    /// Append-only handle; truncated at each flush publication. Shared:
    /// in GroupCommit mode the committer thread appends and flush may
    /// truncate — one mutex, always taken alone (never nested), so a
    /// flush can never interleave a group's append-and-apply window.
    ///
    /// GLOBAL LOCK ORDER (PR6-004): `state` → `wal`, and the wal lock is
    /// innermost — no path may hold it while acquiring `state` (or any
    /// lock a `state` holder could want). Write, flush, checkpoint and
    /// the background compactor all follow it. The deadlock + ack matrix
    /// in tests/pr6_004_concurrency.rs is the standing proof; extend it
    /// (or fix the code) if a new path ever needs a second lock.
    pub(crate) wal: Arc<Mutex<File>>,
    /// Outermost lock of the `state` → `wal` ordering — see `wal`.
    pub(crate) state: Arc<RwLock<State>>,
    /// GroupCommit mode only: the Db's own sender (dropping it makes the
    /// queue disconnect and lets the committer exit) and the committer
    /// thread itself, joined on drop.
    queue_tx: Option<mpsc::Sender<Batch>>,
    committer: Option<std::thread::JoinHandle<()>>,
    /// Commit fsyncs so far — one per batch (Sync) or one per group
    /// (GroupCommit); flush truncation syncs are not counted.
    fsyncs: Arc<AtomicU64>,
    /// SE2-M7 — shared block cache (None when cache_bytes = 0). Readers
    /// consult and feed it; it never changes an answer.
    cache: Option<Arc<BlockCache>>,
    /// SE2-M8 — read-path instrumentation (the QA spec's truth layer):
    /// cumulative atomics shared with every reader the Db opens.
    stats: Arc<Stats>,
    /// P3-M2 — write-path instrumentation (design §21), shared with the
    /// committer thread in GroupCommit mode.
    wstats: Arc<WriteStats>,
    /// P5-M38 — the flush pipe: every flush serializes on it (Sync write()
    /// trigger, explicit flush(), the GroupCommit committer), so one
    /// flush's phase-C WAL truncate can never race another flush's
    /// unpublished phase-B segments. Taken BEFORE `state`; a path that
    /// might flush must drop its state guard first (no path holds `state`
    /// while blocking on the pipe).
    flush_pipe: Arc<Mutex<()>>,
    /// P3-M8 — the background compactor thread (None when
    /// `compact_background` is off or the trigger is 0) and its handshake.
    /// The signal lives even without the thread so the write path and
    /// `wait_compactor_idle` need no Option plumbing — an unarmed signal
    /// is never pending.
    compactor: Option<std::thread::JoinHandle<()>>,
    compactor_signal: Arc<CompactorSignal>,
    /// P4-M5 — the sampled per-request read trace (empty while disabled).
    trace: TraceState,
    /// P5-M35 — control-plane lock-wait counters (prof001): the
    /// stats()/resolve_* surface's guard waits, pooled per family.
    control: ControlStats,
    /// PR6-R2-003 test hook — one-shot Sync-path WAL append failure,
    /// armed from `Config::wal_fail_next` (consumed on the next frame;
    /// production configs never arm it).
    pub(crate) wal_fail_next: AtomicBool,
    /// `Config::wal_sync_fail_next`, consumed on the next Sync-path sync.
    wal_sync_fail_next: AtomicBool,
    /// MRFC-0080 R4 — set once a newer replication term deposed this
    /// node: client writes are refused, replicated frames still apply.
    fenced: Arc<RwLock<Option<String>>>,
    /// Admission: a client write holds it shared from the fenced check to
    /// its ack; `fence()` takes it exclusively, so it returns only once
    /// every write that passed the check is acknowledged — `last_seq()`
    /// read after it covers them all (PROD-3 review).
    admit: RwLock<()>,
    /// MRFC-0080 R4b — the synchronous-replication wait, when armed.
    commit_gate: std::sync::OnceLock<CommitGate>,
}

/// P4-M5 — bounded, sampled per-request read trace. `record` assigns the
/// request sequence and keeps the record only when the Nth-request sample
/// fires; callers never touch this while `trace_every == 0` (the wrapper
/// guards), so a disabled trace costs nothing.
#[derive(Debug)]
struct TraceState {
    inner: Mutex<TraceInner>,
}

#[derive(Debug, Default)]
struct TraceInner {
    next_seq: u64,
    records: Vec<ReadTraceRecord>,
}

impl TraceState {
    fn new() -> Self {
        TraceState {
            inner: Mutex::new(TraceInner::default()),
        }
    }

    fn record(&self, every: u64, rec: ReadTraceRecord) {
        let mut t = self.inner.lock().unwrap();
        let seq = t.next_seq;
        t.next_seq += 1;
        if !seq.is_multiple_of(every) {
            return;
        }
        if t.records.len() < MAX_TRACE_RECORDS {
            t.records.push(ReadTraceRecord { seq, ..rec });
        }
    }
}

/// P3-M2 — the checkpoint_now admin surface (design §22): the publication
/// generation of the checkpoint just written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub generation: u64,
}

struct OpenedDb {
    lock: File,
    wal: File,
    state: State,
    cache: Option<Arc<BlockCache>>,
    stats: Arc<Stats>,
    wstats: Arc<WriteStats>,
}

pub(crate) struct PreparedRestore {
    directory: FileIdentity,
    lock: FileIdentity,
    wal: FileIdentity,
    current: Current,
    state: State,
    stats: Arc<Stats>,
    wstats: Arc<WriteStats>,
}

impl PreparedRestore {
    fn check(&self, dir: &Path) -> Result<(), FormatError> {
        let metadata = std::fs::symlink_metadata(dir).map_err(|e| {
            FormatError::Io(format!("inspect published restore {}: {e}", dir.display()))
        })?;
        if !metadata.is_dir()
            || FileIdentity::read(dir)? != self.directory
            || FileIdentity::read(&dir.join(LOCK_FILE))? != self.lock
        {
            return Err(FormatError::Invalid(
                "published restore directory changed".into(),
            ));
        }
        let wal_path = dir.join(WAL_FILE);
        let wal_metadata = std::fs::symlink_metadata(&wal_path)
            .map_err(|e| FormatError::Io(format!("inspect WAL {}: {e}", wal_path.display())))?;
        if !wal_metadata.is_file() || FileIdentity::read(&wal_path)? != self.wal {
            return Err(FormatError::Invalid(
                "published restore WAL path changed".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct FileIdentity(same_file::Handle);

#[cfg(windows)]
#[derive(PartialEq, Eq)]
struct FileIdentity(u64, [u8; 16]);

impl FileIdentity {
    fn read(path: &Path) -> Result<Self, FormatError> {
        let io = |e| FormatError::Io(format!("read identity for {}: {e}", path.display()));
        #[cfg(unix)]
        {
            same_file::Handle::from_path(path).map(Self).map_err(io)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .map_err(io)?;
            Self::of(&file)
        }
    }

    fn of(file: &File) -> Result<Self, FormatError> {
        let io = |e| FormatError::Io(format!("read open file identity: {e}"));
        #[cfg(unix)]
        {
            file.try_clone()
                .and_then(same_file::Handle::from_file)
                .map(Self)
                .map_err(io)
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
            };
            // Keep the ID rather than an open child handle, which can block the directory move.
            let mut info = FILE_ID_INFO::default();
            // The Windows API writes exactly FILE_ID_INFO into the live output buffer.
            if unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileIdInfo,
                    std::ptr::from_mut(&mut info).cast(),
                    std::mem::size_of::<FILE_ID_INFO>() as u32,
                )
            } == 0
            {
                return Err(io(std::io::Error::last_os_error()));
            }
            Ok(Self(info.VolumeSerialNumber, info.FileId.Identifier))
        }
    }
}

impl Db {
    pub fn open(config: Config) -> Result<Db, FormatError> {
        let opened = Self::recover(&config)?;
        Ok(Self::start(config, opened))
    }

    pub(crate) fn prepare_restore(config: &Config) -> Result<PreparedRestore, FormatError> {
        let OpenedDb {
            mut state,
            lock,
            stats,
            wstats,
            ..
        } = Self::recover(config)?;
        for segment in state.segments.iter() {
            segment.verify_data_blocks()?;
        }
        // Keep the validated state, but close its file-backed readers before publication.
        state.segments = Arc::default();
        lock.sync_all()
            .map_err(|e| FormatError::Io(format!("sync staged LOCK: {e}")))?;
        Ok(PreparedRestore {
            directory: FileIdentity::read(&config.dir)?,
            lock: FileIdentity::read(&config.dir.join(LOCK_FILE))?,
            wal: FileIdentity::read(&config.dir.join(WAL_FILE))?,
            current: Current::read(&config.dir.join("CURRENT"))?,
            state,
            stats,
            wstats,
        })
    }

    pub(crate) fn open_restored(
        target: PathBuf,
        mut prepared: PreparedRestore,
        files: &[SnapshotFile],
    ) -> Result<Db, FormatError> {
        prepared.check(&target)?;
        let lock = lock_directory(&target, false)?;
        if FileIdentity::of(&lock)? != prepared.lock {
            return Err(FormatError::Invalid(
                "published restore lock changed".into(),
            ));
        }
        let current = Current::read(&target.join("CURRENT"))?;
        if current.manifest_generation != prepared.current.manifest_generation
            || current.format_version != prepared.current.format_version
        {
            return Err(FormatError::Invalid(
                "published restore CURRENT changed".into(),
            ));
        }

        let config = Config::new(target);
        let cache = (config.cache_bytes > 0).then(|| BlockCache::new(config.cache_bytes));
        let by_name: HashMap<_, _> = files
            .iter()
            .map(|file| (file.name.as_str(), file))
            .collect();
        let verify = |path: &Path, file: &mut File| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            let entry = by_name.get(name).ok_or_else(|| {
                FormatError::Corrupt(format!(
                    "published restore has no inventory entry for {name}"
                ))
            })?;
            verify_open_snapshot_file(path, file, entry)
        };
        let wal_path = config.dir.join(WAL_FILE);
        let mut wal = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&wal_path)
            .map_err(|e| FormatError::Io(format!("open WAL {}: {e}", wal_path.display())))?;
        if FileIdentity::of(&wal)? != prepared.wal {
            return Err(FormatError::Invalid("published restore WAL changed".into()));
        }
        verify(&wal_path, &mut wal)?;
        crash_park(
            "AIKOQL_V2_SNAP_PARK",
            &config.dir,
            "after_restore_wal_verify",
        );

        let mut segments = Vec::with_capacity(prepared.state.segment_records.len());
        let mut segment_names = HashSet::with_capacity(prepared.state.segment_records.len());
        for record in &prepared.state.segment_records {
            let path = segment_path(&config.dir, record.segment_id);
            let mut file = File::open(&path)
                .map_err(|e| FormatError::Io(format!("open segment {}: {e}", path.display())))?;
            verify(&path, &mut file)?;
            let reader = SegmentReader::open_file(
                &path,
                file,
                cache.clone(),
                Some(Arc::clone(&prepared.stats)),
            )?;
            segments.push(Arc::new(reader));
            segment_names.insert(path);
        }
        for entry in files {
            if entry.name == "CURRENT" || entry.name == WAL_FILE {
                continue;
            }
            let path = config.dir.join(&entry.name);
            if !segment_names.contains(&path) {
                let mut file = File::open(&path).map_err(|e| {
                    FormatError::Io(format!("open published restore {}: {e}", path.display()))
                })?;
                verify_open_snapshot_file(&path, &mut file, entry)?;
            }
        }

        prepared.check(&config.dir)?;
        prepared.state.segments = Arc::new(segments);
        Ok(Self::start(
            config,
            OpenedDb {
                lock,
                wal,
                state: prepared.state,
                cache,
                stats: prepared.stats,
                wstats: prepared.wstats,
            },
        ))
    }

    fn recover(config: &Config) -> Result<OpenedDb, FormatError> {
        let open_t = Instant::now();
        // F-01 (PBT-10) — the config trust boundary: a knob value the
        // format can never serve must fail here, not at the first flush
        // (an acked memtable that can never persist is a silent-loss
        // shape). The publish-side check (segment.rs) still guards direct
        // SegmentWriter users.
        if config.block_target == 0 {
            return Err(FormatError::Invalid("target block size must be > 0".into()));
        }
        let lock = lock_directory(&config.dir, true)?;
        let current_path = config.dir.join("CURRENT");
        let mut current = open_current(&config.dir, &current_path)?;
        let manifest = Manifest::read(&manifest_path(&config.dir, current.manifest_generation))?;
        verify_pair(&current, &manifest)?;
        // P4-M3 — manifest invariants (TDD-STOR-005): impossible metadata
        // fails closed before any reader opens.
        validate_manifest(&manifest, &config.dir)?;
        // A crash before compaction publication may leave unreferenced staging files.
        sweep_compact_staging(&config.dir);
        // Orphan segments (a crash between segment publication and
        // manifest/CURRENT, or compaction leftovers): reported and ignored.
        // They are unreferenced data — a later flush may reuse the id,
        // which is safe because nothing references the orphan.
        // AK-7: deleted, not left behind — one may be a merge's input a snapshot pin kept, holding an erased value. Safe at
        // open: no flush or merge is writing yet, and nothing references it (the WAL holds whatever it had unpublished).
        for id in orphan_segments(&config.dir, &manifest) {
            let p = segment_path(&config.dir, id);
            match std::fs::remove_file(&p) {
                Ok(()) => eprintln!(
                    "aikoql-v2: orphan segment SEGMENT-{id:06}.seg removed (not in manifest)"
                ),
                Err(e) => {
                    eprintln!("aikoql-v2: orphan segment SEGMENT-{id:06}.seg not removed: {e}")
                }
            }
        }

        // SE2-M30 — identity/replica directories: apply every delta log at
        // or below CURRENT's generation (oldest first) — a damaged one
        // fails closed, identity state is unrecoverable without it — and
        // report-and-ignore newer orphans (a crash between log publish and
        // CURRENT, the §24 state-C window: the WAL still holds the frames,
        // so replay rebuilds the same records).
        // SE2-M40 — when a checkpoint exists, its snapshot seeds the maps
        // and only the logs published AFTER it replay (review INV-09):
        // recovery is checkpoint + recent deltas, never the full history.
        let checkpoint = load_newest(&config.dir, current.manifest_generation)?;
        let checkpoint_generation = checkpoint.as_ref().map_or(0, |c| c.generation);
        // PR6-002 — a valid checkpoint plus an incomplete delta set is an
        // invalid state (review P0 Recovery): the coverage validator fails
        // closed on any missing required post-checkpoint delta, per family,
        // intermediate generations included. PR6-R2-002 — the scan reads
        // only CURRENT's manifest and the checkpoint's chains, never a
        // historical manifest.
        validate_delta_coverage(&config.dir, checkpoint.as_ref(), &manifest)?;
        // PR6-001 — the checkpoint's floors bound every recomputed
        // allocator from below: its prune deleted the history those
        // recomputes would otherwise read (ckp009's burned generations).
        let checkpoint_floors = checkpoint.as_ref().map_or((0, 0, 0), |c| {
            (
                c.next_logical_id,
                c.next_replica_id,
                c.next_placement_generation,
            )
        });
        let mut identity: HashMap<ObjectId, LogicalId> = HashMap::new();
        let mut replicas: HashMap<LogicalId, ReplicaId> = HashMap::new();
        if let Some(ckp) = &checkpoint {
            for rec in &ckp.identities {
                merge_identity(&mut identity, rec.oid, rec.lid)?;
            }
            for rec in &ckp.replicas {
                merge_replica(&mut replicas, rec.lid, rec.node, rec.rid)?;
            }
        }
        for log in load_identity_logs(&config.dir, current.manifest_generation)? {
            if log.generation <= checkpoint_generation {
                continue; // subsumed by the checkpoint
            }
            for rec in &log.records {
                merge_identity(&mut identity, rec.oid, rec.lid)?;
            }
        }
        for log in load_replica_logs(&config.dir, current.manifest_generation)? {
            if log.generation <= checkpoint_generation {
                continue; // subsumed by the checkpoint
            }
            for rec in &log.records {
                merge_replica(&mut replicas, rec.lid, rec.node, rec.rid)?;
            }
        }
        for gen in orphan_identity_logs(&config.dir, current.manifest_generation) {
            eprintln!(
                "aikoql-v2: orphan identity log IDENTITY-{gen:06}.log ignored \
                 (generation past CURRENT)"
            );
        }
        for gen in orphan_replica_logs(&config.dir, current.manifest_generation) {
            eprintln!(
                "aikoql-v2: orphan replica log REPLICA-{gen:06}.log ignored \
                 (generation past CURRENT)"
            );
        }
        let mut pending_identity: Vec<IdentityRecord> = Vec::new();
        let mut pending_replicas: Vec<ReplicaRecord> = Vec::new();

        // Referenced segments must open (fail closed on missing/corrupt).
        // SE2-M7: when the block cache is on, every reader the Db opens
        // shares it (reopened segments get a fresh identity — the cache is
        // per-Db, in-memory). SE2-M8: readers also share the read-path
        // stats.
        let cache = (config.cache_bytes > 0).then(|| BlockCache::new(config.cache_bytes));
        let stats = Arc::new(Stats::default());
        let wstats = Arc::new(WriteStats::default());
        let mut segments = Vec::with_capacity(manifest.segments.len());
        let mut readers_by_segment: HashMap<u64, Arc<SegmentReader>> = HashMap::new();
        for rec in &manifest.segments {
            let path = segment_path(&config.dir, rec.segment_id);
            let reader = Arc::new(SegmentReader::open_with(
                &path,
                cache.clone(),
                Some(Arc::clone(&stats)),
            )?);
            // P4-M3 — the manifest record must agree with the segment's own
            // header metadata; a mismatch is corruption, not a read-time
            // surprise.
            if rec.key_min != reader.key_min()
                || rec.key_max != reader.key_max()
                || rec.seq_lo != reader.seq_lo()
                || rec.seq_hi != reader.seq_hi()
                || rec.record_count != reader.entry_count()
            {
                return Err(FormatError::Corrupt(format!(
                    "manifest record for segment {} disagrees with the segment header",
                    rec.segment_id
                )));
            }
            readers_by_segment.insert(rec.segment_id, Arc::clone(&reader));
            segments.push(reader);
        }

        // SE2-M32 — placement directory: apply every delta log ≤ CURRENT's
        // generation (oldest first) through the one merge gate. SE2-M35 —
        // the structural validator runs on the SURVIVING map, not per log:
        // a relocation log supersedes the flush logs' records, and a
        // superseded location naming a compacted-away segment is history,
        // not corruption. What remains must name a manifest segment with
        // an in-range block/entry — anything else fails closed. Newer
        // orphans are reported and ignored (the §24 state-C window: the
        // WAL still holds the ops, replay rebuilds the same records).
        let mut placements: HashMap<ReplicaId, Placement> = HashMap::new();
        if let Some(ckp) = &checkpoint {
            for rec in &ckp.placements {
                merge_placement(&mut placements, rec.rid, rec.placement)?;
            }
        }
        for log in load_placement_logs(&config.dir, current.manifest_generation)? {
            if log.generation <= checkpoint_generation {
                continue; // subsumed by the checkpoint
            }
            for rec in &log.records {
                merge_placement(&mut placements, rec.rid, rec.placement)?;
            }
        }
        // SE2-M40 — the §24 state-C window of a COMPACTION burns placement
        // generations the map never sees (relocation records do not ride
        // the WAL): the recovered allocator must stay above the orphan
        // logs' records too, or the next compaction would re-hand those
        // numbers (review INV-05 / Challenge C). Best-effort — orphans are
        // non-authoritative and must not fail the open (cp009).
        let orphan_pgen_max =
            orphan_placement_max_generation(&config.dir, current.manifest_generation);
        let segment_ids: HashSet<u64> = manifest.segments.iter().map(|s| s.segment_id).collect();
        for (rid, p) in &placements {
            if let Placement::Segment(loc) = p {
                let reader = readers_by_segment.get(&loc.segment_id.0).ok_or_else(|| {
                    FormatError::Corrupt(format!(
                        "placement for replica {rid:?} references segment {} absent from the manifest",
                        loc.segment_id.0
                    ))
                })?;
                let entries = reader.block_entry_count(loc.block_id.0);
                validate_segment_location(loc, &segment_ids, entries)?;
            }
        }
        for gen in orphan_placement_logs(&config.dir, current.manifest_generation) {
            eprintln!(
                "aikoql-v2: orphan placement log PLACEMENT-{gen:06}.log ignored \
                 (generation past CURRENT)"
            );
        }
        let mut pending_placements: Vec<PlacementRecord> = Vec::new();

        // Replay the active WAL (create it if this is the first open).
        // No append mode: on Windows FILE_APPEND_DATA handles cannot
        // SetEndOfFile, and flush truncates the WAL. Writes seek to the
        // end under the wal lock — the state lock held across a write
        // (SE-05) keeps exactly one writer in the append window.
        let wal_path = config.dir.join(WAL_FILE);
        if config.retain_log {
            std::fs::create_dir_all(config.dir.join(RLOG_DIR))
                .map_err(|e| FormatError::Io(format!("create rlog: {e}")))?;
        }
        let mut wal = OpenOptions::new()
            .create(true)
            .truncate(false) // the WAL holds acked batches — never truncate on open
            .read(true)
            .write(true)
            .open(&wal_path)
            .map_err(|e| FormatError::Io(format!("open WAL {}: {e}", wal_path.display())))?;
        // Replay bypasses the durability boundary — the frames are already
        // fsynced — but preserves every sequence number.
        let mut active = Memtable::new();
        let mut replay_max = 0;
        // SE2-M39 — replayed object writes re-apply their placement flips;
        // the flip allocator recovers past the logged records (the State's
        // value is the post-loop recovery past everything replayed).
        // SE2-M40 — the seed also clears the orphan logs' burned
        // generations (Challenge C): a replayed flip must never re-hand a
        // number a state-C compaction already durably published.
        // PR6-003 — a checkpoint-seeded Memtable already carries the flip
        // the replayed op logged (replay_object_placement skips it):
        // re-applying would displace the durably published generation.
        let mut replay_pgen = placements
            .values()
            .map(|p| p.generation())
            .max()
            .unwrap_or(0)
            .max(orphan_pgen_max)
            + 1;
        // M28 (P0-01 + P1-01) — the replay streams straight from the
        // reader: the WAL is never materialized beside the memtable (the
        // read_to_end buffer was a second copy of the WAL), and each op
        // decodes into this apply closure (no per-frame Vec<Op>). The ops
        // are owned here, so keys and values move into the memtable
        // instead of being cloned out of a materialized frame.
        let mut legacy_postings = false;
        let (consumed, wal_end) = replay_reader(&mut wal, |seq, op| {
            legacy_postings = legacy_postings
                || (current.format_version == FORMAT_VERSION
                    && frame_version(std::slice::from_ref(&op)) == TEMPORAL_WRITER_VERSION);
            match op {
                Op::Put(k, v) => active.apply(k, seq, Some(v)),
                Op::Delete(k) => active.apply(k, seq, None),
                // SE2-M33 — the rid rides the op (spec §17/§18), so
                // replay restores the entry's identity without
                // consulting the directories.
                Op::PutObject(rid, k, v) => {
                    active.apply_object(k, seq, Some(v), rid);
                    Self::replay_object_placement(
                        &mut placements,
                        &mut pending_placements,
                        &mut replay_pgen,
                        rid,
                    )?;
                }
                Op::DeleteObject(rid, k) => {
                    active.apply_object(k, seq, None, rid);
                    Self::replay_object_placement(
                        &mut placements,
                        &mut pending_placements,
                        &mut replay_pgen,
                        rid,
                    )?;
                }
                // SE2-M30 — a replayed create re-pends its records:
                // the next flush re-exports them, so an identity that
                // only ever lived in a truncated WAL still lands in a
                // log (the merge rule makes the duplicate harmless).
                // SE2-M32 — the placement record is the exact one the
                // live apply produced (its generation rides the op):
                // the PL-005 gate treats the replay as a duplicate of
                // the logged record, or stale against a newer one.
                Op::CreateObject {
                    oid,
                    lid,
                    rid,
                    pgen,
                } => {
                    merge_identity(&mut identity, oid, lid)?;
                    pending_identity.push(IdentityRecord { oid, lid });
                    merge_replica(&mut replicas, lid, LOCAL_NODE_ID, rid)?;
                    pending_replicas.push(ReplicaRecord {
                        lid,
                        node: LOCAL_NODE_ID,
                        rid,
                    });
                    let placement = Placement::Memtable { generation: pgen };
                    merge_placement(&mut placements, rid, placement)?;
                    pending_placements.push(PlacementRecord { rid, placement });
                }
            }
            replay_max = replay_max.max(seq);
            Ok(())
        })?;
        if current.format_version == FORMAT_VERSION {
            // Raw scans hide object rows and versions shadowed by tombstones.
            'prefixes: for prefix in TEMPORAL_POSTING_PREFIXES {
                if legacy_postings {
                    break;
                }
                let end = prefix_end(prefix);
                for segment in &segments {
                    if segment.has_stored_key(prefix, end.as_deref())? {
                        legacy_postings = true;
                        break 'prefixes;
                    }
                }
            }
            if legacy_postings {
                current.format_version = TEMPORAL_WRITER_VERSION;
                Current::publish_with_writer_fence(&current_path, &current)?;
            }
        }
        if consumed != wal_end {
            // torn tail: drop the partial final frame (it was never acked)
            wal.set_len(consumed)
                .map_err(|e| FormatError::Io(format!("WAL truncate: {e}")))?;
            wal.sync_all()
                .map_err(|e| FormatError::Io(format!("WAL sync: {e}")))?;
        }
        let segment_max = manifest
            .segments
            .iter()
            .map(|s| s.seq_hi)
            .max()
            .unwrap_or(0);
        let next_seq = replay_max.max(segment_max) + 1;
        let next_segment_id = manifest
            .segments
            .iter()
            .map(|s| s.segment_id)
            .max()
            .unwrap_or(0)
            + 1;
        // SE2-M30 — the allocators recover past every id that ever existed
        // (logs + replayed WAL): ids are never reused after restart (§32
        // ID-014) or deletion (§49).
        let next_logical_id =
            (identity.values().map(|l| l.0).max().unwrap_or(0) + 1).max(checkpoint_floors.0);
        let next_replica_id =
            (replicas.values().map(|r| r.0).max().unwrap_or(0) + 1).max(checkpoint_floors.1);
        // SE2-M32 — placement generations recover past the newest applied
        // record (logs + replayed WAL); the gate ignores anything older,
        // so the map maximum IS the maximum ever allocated. SE2-M40 — the
        // orphan logs' burned generations clear too (Challenge C): a
        // generation durably published in a state-C window is never
        // re-handed (INV-05), however invisible its records are to the
        // recovered map.
        let next_placement_generation = (placements
            .values()
            .map(|p| p.generation())
            .max()
            .unwrap_or(0)
            .max(orphan_pgen_max)
            + 1)
        .max(checkpoint_floors.2);
        // SE2-M40 — the checkpoint trigger's budget resumes from the bytes
        // published after the newest checkpoint (leftover pre-checkpoint
        // logs are dead weight the next prune sweeps, not replay work).
        let bytes_since_checkpoint = directory_log_bytes(&config.dir, checkpoint_generation)?;

        // P5-M40 — the authoritative backlog at open: one scan_l0 pass
        // over the manifest (O(segments) once per open, never per write).
        let (l0_count, l0_bytes, l1_bytes) = scan_l0(&manifest.segments);
        let state = State {
            current_version: current.format_version,
            active,
            immutables: vec![],
            flush_broken: None,
            segments: Arc::new(segments),
            segment_positions: manifest
                .segments
                .iter()
                .enumerate()
                .map(|(i, rec)| (rec.segment_id, i))
                .collect(),
            l1_routed_prefix: routed_l1_prefix(&manifest.segments),
            segment_records: manifest.segments,
            l0_count,
            l0_bytes,
            l1_bytes,
            next_seq,
            next_segment_id,
            generation: manifest.generation,
            identity,
            replicas,
            pending_identity,
            pending_replicas,
            next_logical_id,
            next_replica_id,
            placements,
            pending_placements,
            next_placement_generation,
            bytes_since_checkpoint,
            // PR6-002 — the current manifest is authoritative: it records
            // the newest published generation per family (monotone by
            // construction, so nothing replayed can exceed it). PR6-R2-002
            // — the chains ride the same authority.
            identity_floor: manifest.identity_floor,
            replica_floor: manifest.replica_floor,
            placement_floor: manifest.placement_floor,
            identity_chain: manifest.identity_chain,
            replica_chain: manifest.replica_chain,
            placement_chain: manifest.placement_chain,
            snapshot_pins: HashSet::new(),
            pin_skipped: Vec::new(),
        };
        // P3-M2 — wall time and bytes replayed reflect recovery.
        wstats
            .recovery_ms
            .store(open_t.elapsed().as_millis() as u64, Ordering::Relaxed);
        wstats.wal_replay_bytes.store(consumed, Ordering::Relaxed);
        Ok(OpenedDb {
            lock,
            wal,
            state,
            cache,
            stats,
            wstats,
        })
    }

    fn start(config: Config, opened: OpenedDb) -> Db {
        let OpenedDb {
            lock,
            wal,
            state,
            cache,
            stats,
            wstats,
        } = opened;
        let wal = Arc::new(Mutex::new(wal));
        let state = Arc::new(RwLock::new(state));
        let fsyncs = Arc::new(AtomicU64::new(0));
        // P5-M38 — the flush pipe (see the Db field): one per store, shared
        // with the committer so its group flushes serialize with the rest.
        let flush_pipe = Arc::new(Mutex::new(()));
        // shared with the committer: it fences the engine when it can no
        // longer write (an fsync error, a tail it cannot cut back)
        let fenced: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        let (queue_tx, committer) = if config.durability == DurabilityMode::GroupCommit {
            let (tx, rx) = mpsc::channel();
            let handle = {
                let wal = Arc::clone(&wal);
                let state = Arc::clone(&state);
                let config = config.clone();
                let fsyncs = Arc::clone(&fsyncs);
                let cache = cache.clone();
                let stats = Arc::clone(&stats);
                let wstats = Arc::clone(&wstats);
                let flush_pipe = Arc::clone(&flush_pipe);
                let fenced = Arc::clone(&fenced);
                std::thread::spawn(move || {
                    committer_loop(
                        rx, wal, state, flush_pipe, config, fsyncs, cache, stats, wstats, fenced,
                    )
                })
            };
            (Some(tx), Some(handle))
        } else {
            (None, None)
        };
        // P3-M8 — the background compactor (the committer-thread pattern):
        // spawned whenever auto-compaction can ever fire, joined on drop.
        let compactor_signal = CompactorSignal::new();
        let compactor = if config.compact_background && config.l0_compact_trigger > 0 {
            let state = Arc::clone(&state);
            let config = config.clone();
            let cache = cache.clone();
            let stats = Arc::clone(&stats);
            let wstats = Arc::clone(&wstats);
            let signal = Arc::clone(&compactor_signal);
            Some(std::thread::spawn(move || {
                compactor_loop(config, state, cache, stats, wstats, signal)
            }))
        } else {
            None
        };
        let wal_fail_next_armed = config.wal_fail_next;
        let wal_sync_fail_next_armed = config.wal_sync_fail_next;
        Db {
            config,
            _lock: lock,
            wal,
            state,
            queue_tx,
            committer,
            fsyncs,
            cache,
            stats,
            wstats,
            flush_pipe,
            compactor,
            compactor_signal,
            trace: TraceState::new(),
            control: ControlStats::default(),
            wal_fail_next: AtomicBool::new(wal_fail_next_armed),
            wal_sync_fail_next: AtomicBool::new(wal_sync_fail_next_armed),
            fenced,
            admit: RwLock::new(()),
            commit_gate: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn require_temporal_writer(&self) -> Result<(), FormatError> {
        require_temporal_writer(&mut self.state.write().unwrap(), &self.config.dir)
    }

    /// P3-M2 (design §21) — the whole observable surface in one snapshot:
    /// read path (SE2-M8), write path, segment inventory, cache.
    /// P5-M35 — the control-plane counters record this call's own guard
    /// wait (prof001: wait only, not the hold).
    pub fn stats(&self) -> DbStats {
        let t = Instant::now();
        let state = self.state.read().unwrap();
        self.control
            .stats_wait_ns
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.control.stats_waits.fetch_add(1, Ordering::Relaxed);
        let count = state.segments.len() as u64;
        // P5-M40 — the authoritative backlog doubles as the inventory sum
        // (l0_bytes + l1_bytes ≡ Σ file_size; the parity invariant lba002
        // pins after every structural change).
        let (l0_count, l0_bytes, l1_bytes) =
            (state.l0_count as u64, state.l0_bytes, state.l1_bytes);
        let bytes = l0_bytes + l1_bytes;
        drop(state);
        DbStats {
            read: self.stats.snapshot(),
            object_lookup: self.stats.object_lookup_snapshot(),
            write: self.wstats.snapshot(self.fsyncs.load(Ordering::SeqCst)),
            segments: SegmentStats {
                count,
                bytes,
                l0_count,
                l0_bytes,
                l1_bytes,
            },
            cache: self.cache.as_ref().map(|c| c.stats()).unwrap_or_default(),
            control: self.control.snapshot(),
        }
    }

    /// P5-M40 — the debug validator: recompute the backlog from the
    /// manifest records (scan_l0) and count the invocation. The
    /// authoritative counters must match this after every structural
    /// change (lba002); production paths never call it.
    #[doc(hidden)]
    pub fn debug_scan_l0(&self) -> (usize, u64, u64) {
        let t = Instant::now();
        let state = self.state.read().unwrap();
        let scan = scan_l0(&state.segment_records);
        self.wstats
            .scan_l0_ns
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.wstats.scan_l0_calls.fetch_add(1, Ordering::Relaxed);
        scan
    }

    /// P5-M44 — cell instrumentation: the restart-table footprint across
    /// the open segments — (table bytes, restart key bytes, restart
    /// count). Doc-hidden debug; never a production path.
    #[doc(hidden)]
    pub fn debug_restart_metadata(&self) -> Result<(u64, u64, u64), FormatError> {
        let state = self.state.read().unwrap();
        let (mut table, mut keys, mut restarts) = (0u64, 0u64, 0u64);
        for seg in state.segments.iter() {
            let (t, k, r) = seg.debug_restart_metadata()?;
            table += t;
            keys += k;
            restarts += r;
        }
        Ok((table, keys, restarts))
    }

    /// P3-M8 — block until the compactor drains: every kicked merge has
    /// finished (or failed) and the write path's backpressure wait would
    /// not block. No-op when the compactor is off (`compact_background`
    /// false or trigger 0): an unarmed signal is never pending.
    pub fn wait_compactor_idle(&self) {
        self.compactor_signal.wait_idle();
    }

    /// P3-M8 — the last failed background merge's error text (None = none
    /// yet, or the compactor is off).
    pub fn last_compaction_error(&self) -> Option<String> {
        self.wstats.compaction_error.lock().unwrap().clone()
    }

    /// P3-M2 — the admin checkpoint (design §22): publish the live
    /// directory state NOW, at the current generation, outside the
    /// checkpoint_bytes trigger.
    pub fn checkpoint_now(&self) -> Result<CheckpointInfo, FormatError> {
        let mut state = self.state.write().unwrap();
        Self::write_checkpoint(&self.config, &mut state, &self.wstats)?;
        Ok(CheckpointInfo {
            generation: state.generation,
        })
    }

    /// One batch, one sequence (design refinement: sequence is per-batch).
    /// GroupCommit mode routes through the commit queue — the same
    /// pipeline, executed by the committer thread one group at a time.
    /// PR#2 review SE-05: `&self` — with concurrent writers, the Sync/Async
    /// path holds the state lock across seq assignment → append → sync →
    /// apply, mirroring commit_group. That keeps WAL frame order == seq
    /// order (replay enforces strictly increasing seqs) and apply-before-
    /// ack visibility. Lock order is state → wal, never the reverse.
    pub fn write(&self, ops: &[Op]) -> Result<u64, FormatError> {
        let seq = self.write_at(ops, None)?;
        if let Some(gate) = self.commit_gate.get() {
            gate(seq).map_err(|e| FormatError::Io(format!("not replicated: {e}")))?;
        }
        Ok(seq)
    }

    /// MRFC-0080 R4b — arm the synchronous-replication wait (once).
    pub fn set_commit_gate(&self, gate: CommitGate) {
        let _ = self.commit_gate.set(gate);
    }

    /// MRFC-0080 R1 — apply one leader frame under the leader's seq.
    /// `seq` below the next seq is a re-delivery (no-op), above it a gap
    /// (error — the follower never holds a hole). Sync mode only.
    pub fn apply_replicated(&self, seq: u64, ops: &[Op]) -> Result<u64, FormatError> {
        if self.config.durability != DurabilityMode::Sync {
            return Err(FormatError::Invalid(
                "apply_replicated requires DurabilityMode::Sync".into(),
            ));
        }
        self.write_at(ops, Some(seq))
    }

    /// One frame onto the WAL's end (the caller sought there), synced
    /// when the mode says so. Any error leaves the caller to cut the tail
    /// back: nothing here is acknowledged until this returns Ok.
    fn append_frame(&self, wal: &mut std::fs::File, frame: &[u8]) -> Result<(), FormatError> {
        // PR6-R2-003 test hook — the frame is NOT appended: the
        // reservations carried in the ops never become durable. What
        // happens to them across a restart is exactly the contract under
        // test (acknowledged ids never reused; an unacknowledged
        // reservation may recycle — nothing ever observed it).
        if self.wal_fail_next.swap(false, Ordering::Relaxed) {
            return Err(FormatError::Io(
                "injected WAL append failure (wal_fail_next)".into(),
            ));
        }
        wal.write_all(frame)
            .map_err(|e| FormatError::Io(format!("WAL append: {e}")))?;
        if self.config.durability == DurabilityMode::Sync {
            let t = Instant::now();
            if self.wal_sync_fail_next.swap(false, Ordering::Relaxed) {
                return Err(FormatError::Io(
                    "WAL sync: injected failure (wal_sync_fail_next)".into(),
                ));
            }
            wal.sync_all()
                .map_err(|e| FormatError::Io(format!("WAL sync: {e}")))?;
            record_latency_us(
                &self.wstats.fsync_latency_us_buckets,
                t.elapsed().as_micros() as u64,
            );
            self.fsyncs.fetch_add(1, Ordering::SeqCst);
        }
        self.wstats
            .wal_bytes
            .fetch_add(frame.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// MRFC-0080 R4 — refuse every client write from now on (a newer
    /// term deposed this node); `why` rides each refusal.
    pub fn fence(&self, why: String) {
        // justified: RwLock poison is unrecoverable
        // Drain first: a write that already passed the check finishes (and
        // is acked) before the fence returns; later ones see the reason.
        let _drained = self.admit.write().unwrap();
        *self.fenced.write().unwrap() = Some(why); // a newer reason replaces
    }

    /// Why client writes are refused, when they are (a fence, from a newer
    /// term, a planned stop, or a disk fault) — None while the db writes.
    pub fn fence_reason(&self) -> Option<String> {
        // justified: RwLock poison is unrecoverable
        self.fenced.read().unwrap().clone()
    }

    /// MRFC-0080 R1 — the newest committed seq (0 on an empty db): a
    /// follower's resume point.
    pub fn last_seq(&self) -> u64 {
        self.state.read().unwrap().next_seq - 1
    }

    /// MRFC-0080 R1 — up to `max` frames with seq > `after`, contiguous
    /// from `after + 1`, from the archive then the active WAL. A frame no
    /// longer held (released, or truncated before `retain_log` was on) is
    /// a gap error: the follower must re-bootstrap.
    pub fn log_since(&self, after: u64, max: usize) -> Result<Vec<WalFrame>, FormatError> {
        // The WAL is read first, under its lock: a flush archives THEN
        // truncates under the same lock, so the archive listing taken
        // afterwards can only overlap the WAL bytes (deduped by seq below),
        // never miss a frame between them.
        let wal_bytes = {
            let mut wal = self.wal.lock().unwrap();
            let mut buf = Vec::new();
            wal.seek(SeekFrom::Start(0))
                .and_then(|_| wal.read_to_end(&mut buf))
                .map_err(|e| FormatError::Io(format!("WAL read: {e}")))?;
            buf
        };
        let next = self.last_seq() + 1;
        let mut sources = Vec::new();
        if self.config.retain_log {
            // shortcut: reads every archive file per call; seek by file
            // name (first seq) once catch-up volume makes it matter.
            for (_, path) in rlog_files(&self.config.dir)? {
                sources.push(
                    std::fs::read(&path)
                        .map_err(|e| FormatError::Io(format!("read {}: {e}", path.display())))?,
                );
            }
        }
        sources.push(wal_bytes);
        let mut out = Vec::new();
        let mut last = after;
        'sources: for bytes in &sources {
            let (frames, _) = replay_frames(bytes)?;
            for f in frames {
                if f.seq <= last {
                    continue;
                }
                if f.seq != last + 1 {
                    return Err(FormatError::Invalid(format!(
                        "replication log gap: frame {} after {last} (re-bootstrap the follower)",
                        f.seq
                    )));
                }
                last = f.seq;
                out.push(f);
                if out.len() >= max {
                    break 'sources;
                }
            }
        }
        if out.is_empty() && after + 1 < next {
            return Err(FormatError::Invalid(format!(
                "replication log gap: frames {}..{next} are no longer held",
                after + 1
            )));
        }
        Ok(out)
    }

    /// MRFC-0080 R1 — drop archive files every frame of which is at or
    /// below `upto` (the slowest follower's acked seq). A file's range ends
    /// where the next file starts, so the newest file is always kept.
    pub fn release_log(&self, upto: u64) -> Result<(), FormatError> {
        let files = rlog_files(&self.config.dir)?;
        for pair in files.windows(2) {
            if pair[1].0 <= upto + 1 {
                std::fs::remove_file(&pair[0].1).map_err(|e| {
                    FormatError::Io(format!("release {}: {e}", pair[0].1.display()))
                })?;
            }
        }
        // AK-7: the newest file goes too once its last frame is released (it may hold an erased record's write; the
        // active WAL resumes right after it, and a consumer further behind re-bootstraps from a snapshot)
        if let Some((first, path)) = files.last().filter(|(first, _)| *first <= upto) {
            let bytes = std::fs::read(path)
                .map_err(|e| FormatError::Io(format!("read {}: {e}", path.display())))?;
            let last = replay_frames(&bytes)?.0.last().map_or(*first, |f| f.seq);
            if last <= upto {
                std::fs::remove_file(path)
                    .map_err(|e| FormatError::Io(format!("release {}: {e}", path.display())))?;
            }
        }
        Ok(())
    }

    fn write_at(&self, ops: &[Op], expected: Option<u64>) -> Result<u64, FormatError> {
        if ops.is_empty() {
            return Err(FormatError::Invalid("empty write batch".into()));
        }
        // L-12 (TDD-028) — the segment format's key fields are u16: a
        // longer key would silently truncate at publish. Reject at the API
        // trust boundary, before the WAL ack — never a truncated key on
        // disk. publish carries the same guard for direct callers.
        for op in ops {
            let k = match op {
                Op::Put(k, _) | Op::Delete(k) | Op::PutObject(_, k, _) | Op::DeleteObject(_, k) => {
                    k
                }
                // a CreateObject carries no key (wal.rs Op doc)
                Op::CreateObject { .. } => continue,
            };
            if k.len() > u16::MAX as usize {
                return Err(FormatError::Invalid(format!(
                    "key length {} exceeds the {} byte format limit",
                    k.len(),
                    u16::MAX
                )));
            }
        }
        // Held to the end of this call: the check below and the commit are
        // one step as far as `fence()` can tell.
        let _admitted = expected.is_none().then(|| self.admit.read().unwrap());
        if expected.is_none() {
            // justified: RwLock poison is unrecoverable
            if let Some(why) = self.fenced.read().unwrap().as_ref() {
                return Err(FormatError::Stale(format!("not leader: {why}")));
            }
            // park hook (no-op unset): a client write that passed the check
            crash_park("AIKOQL_V2_ADMIT_PARK", &self.config.dir, "after_admit");
        }
        if expected.is_none() && self.config.durability == DurabilityMode::GroupCommit {
            let seq = self.writer()?.write(ops)?;
            // The committer applied and (if the threshold fired) flushed
            // before the ack — the L0 count is current. SE2-M10 trigger.
            self.maybe_compact()?;
            return Ok(seq);
        }
        let mut state = self.state.write().unwrap();
        if let Some(why) = &state.flush_broken {
            // checked under the lock the failed publication held: a write admitted before the fence never commits
            return Err(FormatError::Stale(format!(
                "not leader: a flush failed while publishing ({why}): reopen the store, the WAL recovers it"
            )));
        }
        let seq = state.next_seq;
        match expected {
            Some(e) if e < seq => return Ok(e), // re-delivery: already applied
            Some(e) if e > seq => {
                return Err(FormatError::Invalid(format!(
                    "replicated frame {e} skips {seq}: the follower never holds a hole"
                )))
            }
            _ => {}
        }
        let frame = encode_frame(seq, ops)?;
        if state.current_version == FORMAT_VERSION && frame_version(ops) == TEMPORAL_WRITER_VERSION
        {
            require_temporal_writer(&mut state, &self.config.dir)?;
        }
        {
            let mut wal = self.wal.lock().unwrap();
            let end = wal
                .seek(SeekFrom::End(0))
                .map_err(|e| FormatError::Io(format!("WAL seek: {e}")))?;
            if let Err(e) = self.append_frame(&mut wal, &frame) {
                // PROD-6: the frame is not durable, so nothing of it may
                // stay. A torn tail left in place would sit BEFORE every
                // later frame, and replay stops at the first torn frame —
                // the acked writes behind it would be lost at the next
                // open. If the tail cannot be cut back, stop taking client
                // writes: an unacked failure is safe, a silent hole is not.
                if let Err(cut) = wal.set_len(end) {
                    // justified: RwLock poison is unrecoverable
                    *self.fenced.write().unwrap() = Some(format!(
                        "the WAL could not be rolled back after a failed append ({cut})"
                    ));
                } else if is_sync_failure(&e) {
                    // After an fsync error the kernel may have marked the
                    // dirty pages clean: what the log holds past here cannot
                    // be trusted, so cutting the tail and carrying on is not
                    // enough — stop taking client writes and say why.
                    // justified: RwLock poison is unrecoverable
                    *self.fenced.write().unwrap() =
                        Some(format!("the WAL could not be synced ({e})"));
                }
                return Err(e);
            }
        }
        // PROD-6: the seq is taken only once its frame is durable. A failed
        // append returned above with `next_seq` untouched — `last_seq`
        // never names a write that does not exist, and the replication
        // log has no hole for a follower to stall on.
        state.next_seq += 1;
        for op in ops {
            match op {
                Op::Put(k, v) => state.active.apply(k.clone(), seq, Some(v.clone())),
                Op::Delete(k) => state.active.apply(k.clone(), seq, None),
                // SE2-M33 — the object ops apply exactly like the byte ops;
                // the rid rides the op, the identity maps already hold the
                // create (acked == visible, the M6 rule).
                Op::PutObject(rid, k, v) => {
                    state
                        .active
                        .apply_object(k.clone(), seq, Some(v.clone()), *rid);
                    let State {
                        placements,
                        pending_placements,
                        next_placement_generation,
                        ..
                    } = &mut *state;
                    Self::apply_object_placement(
                        placements,
                        pending_placements,
                        next_placement_generation,
                        *rid,
                    )?;
                }
                Op::DeleteObject(rid, k) => {
                    state.active.apply_object(k.clone(), seq, None, *rid);
                    let State {
                        placements,
                        pending_placements,
                        next_placement_generation,
                        ..
                    } = &mut *state;
                    Self::apply_object_placement(
                        placements,
                        pending_placements,
                        next_placement_generation,
                        *rid,
                    )?;
                }
                // SE2-M30 — a create applies its identity BEFORE the ack
                // (acked == durable AND visible, the M6 rule): the maps
                // hold it immediately and the pending records ride the
                // next flush publication.
                Op::CreateObject {
                    oid,
                    lid,
                    rid,
                    pgen,
                } => {
                    merge_identity(&mut state.identity, *oid, *lid)?;
                    // MRFC-0080 R1 — a replicated create carries the
                    // leader's ids: allocate past them (a no-op on the
                    // leader, whose reservation already did).
                    state.next_logical_id = state.next_logical_id.max(lid.0 + 1);
                    state.next_replica_id = state.next_replica_id.max(rid.0 + 1);
                    state.next_placement_generation = state.next_placement_generation.max(pgen + 1);
                    state.pending_identity.push(IdentityRecord {
                        oid: *oid,
                        lid: *lid,
                    });
                    merge_replica(&mut state.replicas, *lid, LOCAL_NODE_ID, *rid)?;
                    state.pending_replicas.push(ReplicaRecord {
                        lid: *lid,
                        node: LOCAL_NODE_ID,
                        rid: *rid,
                    });
                    // SE2-M32 — §14: physical placement initially = the
                    // memtable, at the generation reserved in the op.
                    let placement = Placement::Memtable { generation: *pgen };
                    merge_placement(&mut state.placements, *rid, placement)?;
                    state.pending_placements.push(PlacementRecord {
                        rid: *rid,
                        placement,
                    });
                }
            }
        }
        // P5-M38 — the trigger check runs under the lock, the flush runs
        // OUTSIDE it (through the flush pipe): the guard is dropped before
        // the pipe is acquired, so this writer never blocks the pipe while
        // holding the state lock.
        let need_flush = state.active.bytes() >= self.config.memtable_bytes;
        drop(state);
        if need_flush {
            self.flush()?;
        }
        self.maybe_compact()?;
        Ok(seq)
    }

    /// SE2-M10 — the L0 trigger: a write path that leaves at least
    /// `l0_compact_trigger` L0 segments compacts them (KeepAll) into one
    /// L1, so the steady state is one L1 + the active L0 and a get
    /// considers ≤ 2 segments. Explicit flush() is the caller's checkpoint
    /// and never triggers. SE2-M16 — the size tier gates the merge: it
    /// only fires once L0's bytes are at least L1's bytes divided by
    /// `l0_tier_ratio` (L1 empty always merges; 0 = count-only M10), so a
    /// growing bulk seed merges at 4, 8, 16, 32… flushes instead of every
    /// 4th — write amplification ~O(n log n) instead of quadratic.
    fn maybe_compact(&self) -> Result<(), FormatError> {
        if self.config.l0_compact_trigger == 0 {
            return Ok(());
        }
        let (l0, l0_bytes, l1_bytes) = {
            let state = self.state.read().unwrap();
            // P5-M40 — the authoritative backlog (State fields, updated
            // at open/flush/compaction): an O(1) read replaces the M35
            // per-write scan_l0 (the R4-P1-01 asymptote). The P3-M2
            // gauges still refresh here (met003); the scan_l0_* counters
            // now count only the debug validator (db.debug_scan_l0).
            let v = (state.l0_count, state.l0_bytes, state.l1_bytes);
            self.wstats
                .compaction_pending_segments
                .store(v.0 as u64, Ordering::Relaxed);
            self.wstats
                .compaction_backlog_bytes
                .store(v.1, Ordering::Relaxed);
            v
        };
        let triggered = l0 >= self.config.l0_compact_trigger;
        let tier_ok = self.config.l0_tier_ratio == 0
            || l1_bytes == 0
            || l0_bytes >= l1_bytes / self.config.l0_tier_ratio as u64;
        if !triggered || !tier_ok {
            return Ok(());
        }
        if !self.config.compact_background {
            self.compact()?;
            return Ok(());
        }
        // P3-M8 — background: kick the compactor and return. Only a write
        // that arrived while a merge was ALREADY in flight blocks, and
        // only over the hard bound — the first triggering write never
        // waits, tier-skips never block, and a failed merge clears the
        // block (liveness by construction).
        let already = self.compactor_signal.kick();
        if already
            && self.config.backlog_hard_bound_bytes > 0
            && l0_bytes > self.config.backlog_hard_bound_bytes
        {
            self.compactor_signal.wait_idle();
        }
        Ok(())
    }

    /// A shared writer handle for group commit. Only GroupCommit mode has
    /// a commit queue — anything else returns Invalid. Drop every handle
    /// before dropping the Db: the committer exits (and the Db's drop
    /// joins it) only once no sender remains.
    pub fn writer(&self) -> Result<CommitWriter, FormatError> {
        match &self.queue_tx {
            Some(tx) => Ok(CommitWriter {
                tx: tx.clone(),
                wstats: Arc::clone(&self.wstats),
            }),
            None => Err(FormatError::Invalid(
                "writer handles require DurabilityMode::GroupCommit".into(),
            )),
        }
    }

    /// Commit fsyncs so far: one per batch (Sync) or one per group
    /// (GroupCommit); none in Async. Flush truncation syncs are not
    /// counted.
    pub fn fsync_count(&self) -> u64 {
        self.fsyncs.load(Ordering::SeqCst)
    }

    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<u64, FormatError> {
        self.write(&[Op::Put(key.to_vec(), value.to_vec())])
    }

    pub fn delete(&self, key: &[u8]) -> Result<u64, FormatError> {
        self.write(&[Op::Delete(key.to_vec())])
    }

    /// SE2-M30 — allocate a new object identity (spec §14 write path,
    /// first half): ObjectId → LogicalId → ReplicaId in ONE WAL frame,
    /// durable per the durability mode, resolvable immediately after the
    /// ack. The ids are reserved under the state lock before the write
    /// commits, so concurrent creates never collide. PR6-R2-003 — the
    /// reuse contract: an acked create's reservation is durable in the
    /// same frame and is never reused; a FAILED create (WAL append
    /// failed, Err returned) left nothing durable, so the reservation
    /// may be recycled after a restart — nothing ever observed it.
    /// ObjectId = sha256(lid.to_le_bytes())
    /// [..16] — unique by the lid reservation, and batch-safe where a
    /// seq-derived id would collide for two creates in one batch; §6.1's
    /// future distributed generation = a documented per-node/instance
    /// salt.
    pub fn create_object(&self) -> Result<ObjectId, FormatError> {
        let (op, oid) = {
            let mut state = self.state.write().unwrap();
            let (lid, rid, pgen) = Self::reserve_identity(&mut state);
            let digest = sha256(&lid.to_bytes());
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&digest[..16]);
            let oid = ObjectId(bytes);
            (
                Op::CreateObject {
                    oid,
                    lid,
                    rid,
                    pgen,
                },
                oid,
            )
        };
        self.write(&[op])?;
        Ok(oid)
    }

    /// SE2-M33 — reserve the identity triple under the state lock
    /// (PR6-R2-003: the reservation rides the caller's frame — an acked
    /// frame makes it durable and never-reused; a failed frame leaves
    /// nothing durable and the reservation may recycle after a restart):
    /// `create_object` derives its ObjectId from the reserved lid;
    /// `put_object`'s new-object arm stamps the caller's ObjectId onto
    /// the reserved triple.
    fn reserve_identity(state: &mut State) -> (LogicalId, ReplicaId, u64) {
        let lid = LogicalId(state.next_logical_id);
        state.next_logical_id += 1;
        let rid = ReplicaId(state.next_replica_id);
        state.next_replica_id += 1;
        let pgen = state.next_placement_generation;
        state.next_placement_generation += 1;
        (lid, rid, pgen)
    }

    /// SE2-M39 — a write moves the replica's newest row into the active
    /// memtable, so the placement flips before the ack: the §13 direct
    /// read trusts it (a Segment placement means no newer row hides in a
    /// memtable). The generation draws from the shared allocator (§32: a
    /// move IS a new generation); WAL replay re-derives the record the
    /// same way, so the live-logged record and the replayed one merge
    /// idempotently (PL-005).
    fn apply_object_placement(
        placements: &mut HashMap<ReplicaId, Placement>,
        pending: &mut Vec<PlacementRecord>,
        next_generation: &mut u64,
        rid: ReplicaId,
    ) -> Result<(), FormatError> {
        let pgen = *next_generation;
        *next_generation += 1;
        let placement = Placement::Memtable { generation: pgen };
        merge_placement(placements, rid, placement)?;
        pending.push(PlacementRecord { rid, placement });
        Ok(())
    }

    /// PR6-003 — the WAL-replay variant: a checkpoint-seeded `Memtable`
    /// already holds the flip the replayed op logged (the snapshot was
    /// taken after it), so re-applying it would allocate a fresh
    /// generation over the durably published one. Segment/Retired entries
    /// still flip — a move after the checkpoint is real state. With no
    /// checkpoint the map starts empty and the skip never fires, so the
    /// SE2-M39 re-pend behaviour is unchanged.
    fn replay_object_placement(
        placements: &mut HashMap<ReplicaId, Placement>,
        pending: &mut Vec<PlacementRecord>,
        next_generation: &mut u64,
        rid: ReplicaId,
    ) -> Result<(), FormatError> {
        if matches!(placements.get(&rid), Some(Placement::Memtable { .. })) {
            return Ok(());
        }
        Self::apply_object_placement(placements, pending, next_generation, rid)
    }

    /// SE2-M33 — the §14 write path: PUT resolves the ObjectId through the
    /// §9.1/§9.2 views. An existing object writes under its own ReplicaId;
    /// an unknown one IS the create — the triple is reserved and
    /// Create+Put ride ONE frame (one seq, one fsync — atomic by
    /// construction, deviation 4). Update never allocates (§15 invariant,
    /// by construction: the existing-object arm resolves through views
    /// whose bodies are pure map reads). Two concurrent first-puts of the
    /// same fresh ObjectId fail closed (the second's reserved identity
    /// conflicts with the first's at the merge gate). PR6-R2-003 — the
    /// new-object arm's reservation is durable only if the frame is: an
    /// acked first-put is never reused; a failed one may recycle.
    pub fn put_object(&self, oid: ObjectId, key: &[u8], value: &[u8]) -> Result<u64, FormatError> {
        let ops = match LocalIdentityDirectory::new(self).resolve(oid)? {
            Some(lid) => {
                let rid = LocalReplicaDirectory::new(self)
                    .resolve_local(lid)?
                    .ok_or_else(|| {
                        FormatError::Corrupt(format!("logical {lid:?} has no local replica"))
                    })?;
                vec![Op::PutObject(rid, key.to_vec(), value.to_vec())]
            }
            None => {
                let (lid, rid, pgen) = {
                    let mut state = self.state.write().unwrap();
                    Self::reserve_identity(&mut state)
                };
                vec![
                    Op::CreateObject {
                        oid,
                        lid,
                        rid,
                        pgen,
                    },
                    Op::PutObject(rid, key.to_vec(), value.to_vec()),
                ]
            }
        };
        self.write(&ops)
    }

    /// SE2-M33 — the §16 delete path: the tombstone carries the object's
    /// own rid, so its identity metadata survives (the directories keep
    /// the mapping; placement eventually Retired — M35). Deleting an
    /// unknown ObjectId is caller misuse — fail closed.
    pub fn delete_object(&self, oid: ObjectId, key: &[u8]) -> Result<u64, FormatError> {
        let lid = LocalIdentityDirectory::new(self)
            .resolve(oid)?
            .ok_or_else(|| {
                FormatError::Invalid(format!("delete_object on unknown ObjectId {oid:?}"))
            })?;
        let rid = LocalReplicaDirectory::new(self)
            .resolve_local(lid)?
            .ok_or_else(|| FormatError::Corrupt(format!("logical {lid:?} has no local replica")))?;
        self.write(&[Op::DeleteObject(rid, key.to_vec())])
    }

    /// SE2-M33/M34 — the §13 read path: resolve → read through the identity
    /// filter. The memtable probe matches the object's OWN entries
    /// (replica_id == rid) — a byte-API row at the same key is another
    /// layer's data and never answers an object read (§11). SE2-M34 lifted
    /// the M33 fail-closed boundary: v3 segments answer through the
    /// rid-filtered bounded probe, newest-first; the object's own tombstone
    /// on disk shadows (None), and v1/v2 segments hold no rid rows.
    pub fn get_object(&self, oid: ObjectId, key: &[u8]) -> Result<Option<Vec<u8>>, FormatError> {
        self.stats
            .object_lookup_calls
            .fetch_add(1, Ordering::Relaxed);
        let Some(lid) = LocalIdentityDirectory::new(self).resolve(oid)? else {
            return Ok(None); // never created — not a read error
        };
        let rid = LocalReplicaDirectory::new(self)
            .resolve_local(lid)?
            .ok_or_else(|| FormatError::Corrupt(format!("logical {lid:?} has no local replica")))?;
        // SE2-M10 — the state guard covers the memtable probes and the
        // segments arc clone; the disk probes run after the guard drops.
        // SE2-M39 §13 — a Segment-placed replica answers placement-direct:
        // its anchor decodes O(RESTART_INTERVAL) entries instead of
        // scanning the key's whole equal-key run. A put flips the placement
        // before its ack, so a Segment placement means no newer row can
        // hide in a memtable. An anchor that doesn't answer (pre-v4
        // segment, stale, or another key of a multi-key object) falls back
        // to the rid-filtered scan, which answers every case.
        let (mem_hit, segments, l1_prefix, direct, index_lookups) = {
            let state = self.state.read().unwrap();
            let (direct, index_lookups) = match state.placements.get(&rid) {
                Some(Placement::Segment(loc)) => (
                    state
                        .segment_positions
                        .get(&loc.segment_id.0)
                        .and_then(|i| state.segments.get(*i).cloned())
                        .map(|seg| (seg, *loc)),
                    1,
                ),
                _ => (None, 0),
            };
            // A Segment placement means no newer row can hide in a
            // memtable; otherwise probe both — a hit (a tombstone too)
            // shadows every segment.
            let mem_hit = if direct.is_some() {
                None
            } else if let Some(e) = state.active.get_by_rid(key, rid) {
                Some(e.value.clone())
            } else {
                state
                    .immutables
                    .iter()
                    .rev()
                    .find_map(|mem| mem.get_by_rid(key, rid).map(|e| e.value.clone()))
            };
            (
                mem_hit,
                Arc::clone(&state.segments),
                state.l1_routed_prefix,
                direct,
                index_lookups,
            )
        };
        self.stats
            .object_segment_index_lookups
            .fetch_add(index_lookups, Ordering::Relaxed);
        if let Some(v) = mem_hit {
            return Ok(v);
        }
        if let Some((seg, loc)) = direct {
            if let Some(e) = seg.get_entry_at(key, rid, loc.block_id.0, loc.entry_offset)? {
                return Ok(if e.flags & FLAG_DELETE != 0 {
                    None
                } else {
                    Some(e.value)
                });
            }
        }
        let mut fallback_checks = 0;
        let result = (|| {
            let (l0, l1) = match l1_prefix {
                Some(prefix) if prefix <= segments.len() => {
                    let (l1, l0) = segments.split_at(prefix);
                    let (start, end) = l1_candidate_bounds(l1, key);
                    (l0, &l1[start..end])
                }
                _ => (&segments[..], &segments[..0]),
            };
            for seg in l0
                .iter()
                .rev()
                .filter(|seg| key_in_segment(seg, key))
                .chain(l1.iter().rev())
            {
                fallback_checks += 1;
                if let Some(e) = seg.get_by_rid(key, rid)? {
                    return Ok(if e.flags & FLAG_DELETE != 0 {
                        None
                    } else {
                        Some(e.value)
                    });
                }
            }
            Ok(None)
        })();
        self.stats
            .object_fallback_segment_checks
            .fetch_add(fallback_checks, Ordering::Relaxed);
        result
    }

    /// SE2-M30 — ObjectId → LogicalId (spec §9.1, the Db-level surface;
    /// the resolver abstractions wrap this in SE2-M31). In-memory: the
    /// maps are rebuilt at open from the delta logs + the active WAL, and
    /// every create applies before its ack.
    pub fn resolve_object(&self, oid: ObjectId) -> Option<LogicalId> {
        let state = self.ctrl_resolve_read();
        state.identity.get(&oid).copied()
    }

    /// SE2-M31 — the local replica of a logical id (spec §9.2): every
    /// create reserves lid → rid 1:1, so a resolved logical always has one
    /// local replica. The topology views delegate here.
    pub(crate) fn resolve_local(&self, lid: LogicalId) -> Option<ReplicaId> {
        let state = self.ctrl_resolve_read();
        state.replicas.get(&lid).copied()
    }

    /// SE2-M32 — the placement of a local replica (spec §9.3): created
    /// replicas carry Memtable placement from birth (§14); flush and
    /// compaction move it. The resolver view delegates here.
    pub(crate) fn resolve_placement(&self, rid: ReplicaId) -> Option<Placement> {
        let state = self.ctrl_resolve_read();
        state.placements.get(&rid).copied()
    }

    /// P5-M35 — one control-plane resolve read: the guard wait is counted
    /// (wait only — the elapsed ns at acquisition, the M21 lock_wait_ns
    /// pattern), pooled across the three resolve paths.
    fn ctrl_resolve_read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        let t = Instant::now();
        let state = self.state.read().unwrap();
        self.control
            .resolve_wait_ns
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.control.resolve_waits.fetch_add(1, Ordering::Relaxed);
        state
    }

    /// PR6-003 — the full directory snapshot at the current generation
    /// (identity + replica + placement maps, the checkpoint builder's own
    /// view): the semantic-equivalence oracle — the live map must equal
    /// the checkpoint/recovered map field for field, and building the
    /// oracle from `DirectoryCheckpoint::from_state` guarantees it can
    /// never drift apart from what gets published.
    pub fn directory_snapshot(&self) -> DirectoryCheckpoint {
        let s = self.state.read().unwrap();
        DirectoryCheckpoint::from_state(
            s.generation,
            &s.identity,
            &s.replicas,
            &s.placements,
            s.next_logical_id,
            s.next_replica_id,
            s.next_placement_generation,
            s.identity_chain, // PR6-R2-002
            s.replica_chain,
            s.placement_chain,
        )
    }

    /// SE2-M38 §45 — the per-directory resident byte estimate: capacity ×
    /// slot size plus the Swiss-table control bytes (allocator overhead
    /// excluded). The memory-gate report's per-directory rows — the
    /// directories share one process, so capacity accounting is the exact
    /// decomposition of their joint footprint.
    pub fn directory_resident_bytes(&self) -> (usize, usize, usize) {
        let s = self.state.read().unwrap();
        let slots = |cap: usize, sz: usize| cap * sz + (cap / 14 + 1) * 16;
        (
            slots(
                s.identity.capacity(),
                std::mem::size_of::<(ObjectId, LogicalId)>(),
            ),
            slots(
                s.replicas.capacity(),
                std::mem::size_of::<(LogicalId, ReplicaId)>(),
            ),
            slots(
                s.placements.capacity(),
                std::mem::size_of::<(ReplicaId, Placement)>(),
            ),
        )
    }

    /// True when at least one object-scoped identity entry exists in this shard.
    pub fn has_objects(&self) -> bool {
        !self.state.read().unwrap().identity.is_empty()
    }

    /// Resident bytes used by the segment-ID routing table (allocator
    /// overhead excluded), using the same capacity estimate as directories.
    pub fn segment_index_resident_bytes(&self) -> usize {
        let s = self.state.read().unwrap();
        let cap = s.segment_positions.capacity();
        cap * std::mem::size_of::<(u64, usize)>() + (cap / 14 + 1) * 16
    }

    /// Newest layer wins: active → immutables → segments (all newest
    /// first). A tombstone in a newer layer shadows an older value.
    /// SE2-M8: the Db-level read-path counters are recorded here — the
    /// segment-level counters (I/O, decode) fire inside the reader.
    /// SE2-M10: the state guard covers only the memtable probes and the
    /// arc clone — the segment probes (bloom, index, disk reads) run after
    /// the guard is dropped, so a cold get never stalls a writer.
    /// SE2-M21: `get_wall_ns` times the whole call (the attribution
    /// denominator), `lock_wait_ns` the state-guard wait, `bloom_probe_ns`
    /// the bloom pre-check; the memtable timer covers the value clone too —
    /// the clone is get work, not attribution residual.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, FormatError> {
        let t_wall = Instant::now();
        // P4-M5 — the trace is a delta of aggregates: snapshot before,
        // snapshot after, publish when sampling fires. Disabled = the
        // pre-M5 body exactly (one plain load).
        let before = (self.config.trace_every != 0).then(|| self.stats.snapshot());
        let out = self.get_inner(key);
        self.stats
            .get_wall_ns
            .fetch_add(t_wall.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if let Some(before) = before {
            self.trace.record(
                self.config.trace_every,
                self.stats.snapshot().delta_of(&before),
            );
        }
        out
    }

    /// SE2-M25 — batch point lookups, answers parallel to the input. Dedups
    /// the key set (`lookups` counts unique keys — duplicates share one
    /// lookup; the M21 accounting pins measure `get` only and stay
    /// untouched), one state guard for the whole batch, one key hash per
    /// unique key across its segment blooms, and one block fetch per block
    /// via `SegmentReader::get_many` — the same resolution rules as `get`
    /// (newest PUT wins, a DELETE shadows everything older).
    pub fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, FormatError> {
        let t_wall = Instant::now();
        // P4-M5 — one record per request (a batch is one request).
        let before = (self.config.trace_every != 0).then(|| self.stats.snapshot());
        let out = self.get_many_inner(keys);
        self.stats
            .get_wall_ns
            .fetch_add(t_wall.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if let Some(before) = before {
            self.trace.record(
                self.config.trace_every,
                self.stats.snapshot().delta_of(&before),
            );
        }
        out
    }

    fn get_many_inner(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, FormatError> {
        let mut first_pos: HashMap<&[u8], usize> = HashMap::with_capacity(keys.len());
        let mut unique: Vec<usize> = Vec::with_capacity(keys.len());
        for (pos, key) in keys.iter().enumerate() {
            if let std::collections::hash_map::Entry::Vacant(e) = first_pos.entry(key) {
                e.insert(pos);
                unique.push(pos);
            }
        }
        self.stats
            .lookups
            .fetch_add(unique.len() as u64, Ordering::Relaxed);

        let mut answers: Vec<Option<Vec<u8>>> = vec![None; keys.len()];
        // R4-P1-03 — positional resolution: one bool per input position,
        // set when the memtable or a segment resolves the key. The old
        // per-resolution O(B) retain (O(B²) worst case per segment pass)
        // becomes one O(B) compaction at the end of each pass.
        let mut resolved: Vec<bool> = vec![false; keys.len()];
        let (mut remaining, segments, l1_routed_prefix) = {
            let t_lock = Instant::now();
            let state = self.state.read().unwrap();
            self.stats
                .lock_wait_ns
                .fetch_add(t_lock.elapsed().as_nanos() as u64, Ordering::Relaxed);
            let t0 = Instant::now();
            let mut remaining = Vec::with_capacity(unique.len());
            for pos in unique {
                let hit = state
                    .active
                    .get(keys[pos])
                    .or_else(|| state.immutables.iter().rev().find_map(|m| m.get(keys[pos])));
                if let Some(e) = hit {
                    self.stats.memtable_hits.fetch_add(1, Ordering::Relaxed);
                    answers[pos] = e.value.clone(); // None = memtable tombstone
                } else {
                    remaining.push(pos);
                }
            }
            self.stats
                .memtable_lookup_ns
                .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            (
                remaining,
                Arc::clone(&state.segments),
                state.l1_routed_prefix,
            )
        };
        // SE2-M22 parity — one key hash per unique key, shared by every
        // segment's bloom probe. R4-P2-02 — the cache is positional: a
        // dense input position indexes a Vec directly (one allocation,
        // no per-probe hashing), the same shape as `resolved`.
        let mut bloom_hashes: Vec<Option<(u64, u64)>> = vec![None; keys.len()];
        let segment_indices = batch_segment_indices(&segments, l1_routed_prefix, keys, &remaining);
        for segment_index in segment_indices.into_iter().rev() {
            let seg = &segments[segment_index];
            self.stats
                .segments_considered
                .fetch_add(1, Ordering::Relaxed);
            let mut wanted: Vec<usize> = Vec::with_capacity(remaining.len());
            for &pos in &remaining {
                // the per-pass compaction keeps remaining ⊆ unresolved
                debug_assert!(!resolved[pos], "remaining holds only unresolved positions");
                let key = keys[pos];
                if key < seg.key_min() || key > seg.key_max() {
                    self.stats
                        .segments_range_skipped
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let t_bloom = Instant::now();
                let (h1, h2) =
                    *bloom_hashes[pos].get_or_insert_with(|| SegmentReader::bloom_hashes(key));
                let may = seg.bloom_may_contain_hashes(h1, h2);
                self.stats
                    .bloom_probe_ns
                    .fetch_add(t_bloom.elapsed().as_nanos() as u64, Ordering::Relaxed);
                if !may {
                    self.stats
                        .segments_bloom_skipped
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                wanted.push(pos);
            }
            if wanted.is_empty() {
                continue;
            }
            self.stats
                .segments_index_searched
                .fetch_add(wanted.len() as u64, Ordering::Relaxed);
            let wanted_keys: Vec<&[u8]> = wanted.iter().map(|&p| keys[p]).collect();
            let found = seg.get_many(&wanted_keys)?;
            for (pos, e) in wanted.into_iter().zip(found) {
                if let Some(e) = e {
                    answers[pos] = if e.flags & FLAG_DELETE != 0 {
                        None // tombstone: shadow everything older
                    } else {
                        Some(e.value)
                    };
                    resolved[pos] = true; // O(1) — no per-resolution retain
                }
            }
            // R4-P1-03 — one O(B) compaction per segment pass; the counter
            // counts the examined elements (the batch_sweep pin).
            self.stats
                .batch_retain_scans
                .fetch_add(remaining.len() as u64, Ordering::Relaxed);
            remaining.retain(|&p| !resolved[p]);
        }
        // duplicates answered from their first position's lookup
        for (pos, key) in keys.iter().enumerate() {
            if let Some(&first) = first_pos.get(key) {
                if first != pos {
                    answers[pos] = answers[first].clone();
                }
            }
        }
        Ok(answers)
    }

    fn get_inner(&self, key: &[u8]) -> Result<Option<Vec<u8>>, FormatError> {
        self.stats.lookups.fetch_add(1, Ordering::Relaxed);
        let (segments, l1_routed_prefix) = {
            let t_lock = Instant::now();
            let state = self.state.read().unwrap();
            self.stats
                .lock_wait_ns
                .fetch_add(t_lock.elapsed().as_nanos() as u64, Ordering::Relaxed);
            // L-27 — the guard HOLD, recorded at the same three exits as the
            // memtable lookup (the guard's scope IS the probes + arc clone —
            // SE2-M10; the stall pin asserts the hold stays in that class).
            let t_hold = Instant::now();
            let t0 = Instant::now();
            if let Some(e) = state.active.get(key) {
                let value = e.value.clone();
                self.stats
                    .memtable_lookup_ns
                    .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.stats
                    .lock_hold_ns
                    .fetch_add(t_hold.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.stats.memtable_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(value);
            }
            for mem in state.immutables.iter().rev() {
                if let Some(e) = mem.get(key) {
                    let value = e.value.clone();
                    self.stats
                        .memtable_lookup_ns
                        .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    self.stats
                        .lock_hold_ns
                        .fetch_add(t_hold.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    self.stats.memtable_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(value);
                }
            }
            self.stats
                .memtable_lookup_ns
                .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.stats
                .lock_hold_ns
                .fetch_add(t_hold.elapsed().as_nanos() as u64, Ordering::Relaxed);
            (Arc::clone(&state.segments), state.l1_routed_prefix)
        };
        // SE2-M22 — one key hash per get, shared by every segment's bloom
        // probe (the per-segment re-hash was ~5-7 sha256s per get). Computed
        // inside the first segment's probe timer so the bloom row keeps
        // meaning "all bloom work for this get" (the M21 accounting pins).
        let mut bloom_hash: Option<(u64, u64)> = None;
        let (l0, l1) = match l1_routed_prefix {
            Some(prefix) if prefix <= segments.len() => {
                let (l1, l0) = segments.split_at(prefix);
                let (start, end) = l1_candidate_bounds(l1, key);
                (l0, &l1[start..end])
            }
            _ => (&segments[..], &segments[..0]),
        };
        let mut l0_skipped = 0u64;
        for seg in l0
            .iter()
            .rev()
            .filter(|seg| {
                let keep = key_in_segment(seg, key);
                if !keep {
                    l0_skipped += 1;
                }
                keep
            })
            .chain(l1.iter().rev())
        {
            self.stats
                .segments_considered
                .fetch_add(1, Ordering::Relaxed);
            // SE2-M7 — bloom pre-check: false positives possible, false
            // negatives never (M1 pin), so skipping a segment the bloom
            // rejects is answer-preserving; it just saves the probe.
            // SE2-M22 — one key hash per get, shared across segments.
            let t_bloom = Instant::now();
            let (h1, h2) = *bloom_hash.get_or_insert_with(|| SegmentReader::bloom_hashes(key));
            let may = seg.bloom_may_contain_hashes(h1, h2);
            self.stats
                .bloom_probe_ns
                .fetch_add(t_bloom.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if !may {
                self.stats
                    .segments_bloom_skipped
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.stats
                .segments_index_searched
                .fetch_add(1, Ordering::Relaxed);
            if let Some(e) = seg.get(key)? {
                if l0_skipped > 0 {
                    self.stats
                        .segments_considered
                        .fetch_add(l0_skipped, Ordering::Relaxed);
                    self.stats
                        .segments_range_skipped
                        .fetch_add(l0_skipped, Ordering::Relaxed);
                }
                return Ok(if e.flags & FLAG_DELETE != 0 {
                    None // tombstone: shadow everything older
                } else {
                    Some(e.value)
                });
            }
        }
        if l0_skipped > 0 {
            self.stats
                .segments_considered
                .fetch_add(l0_skipped, Ordering::Relaxed);
            self.stats
                .segments_range_skipped
                .fetch_add(l0_skipped, Ordering::Relaxed);
        }
        Ok(None)
    }

    /// SE2-M8 — cumulative read-path counters (the QA spec's truth layer).
    /// Db-level counters cover `get` only; the segment-level counters cover
    /// every block load the Db's readers serve (scans and compaction
    /// included — a compaction's I/O is not a point read).
    pub fn read_path_stats(&self) -> ReadPathStats {
        self.stats.snapshot()
    }

    /// Structural work performed by direct object reads since open.
    pub fn object_lookup_stats(&self) -> ObjectLookupStats {
        self.stats.object_lookup_snapshot()
    }

    /// P4-M5 — records currently held by the read trace (0 while disabled).
    pub fn trace_len(&self) -> usize {
        self.trace.inner.lock().unwrap().records.len()
    }

    /// P4-M5 — take the accumulated trace records (request order) and
    /// reset the ring. Draining never affects reads.
    pub fn drain_trace(&self) -> Vec<ReadTraceRecord> {
        let mut t = self.trace.inner.lock().unwrap();
        std::mem::take(&mut t.records)
    }

    /// SE2-M7 — block cache metrics; all zeros when the cache is off
    /// (cache_bytes = 0).
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.as_ref().map(|c| c.stats()).unwrap_or_default()
    }

    /// V2-Adopt — prefix scan, the kernel `StorageEngine` contract: keys
    /// sorted ascending, restricted to [prefix, prefix+∞), ONE entry per
    /// key — the newest layer's head (same layer order as `get`: active →
    /// immutables → segments, newest first). A tombstone in a newer layer
    /// shadows every older value: the key does not appear. Distinct keys
    /// only — the kernel stores history as distinct (koid, ts) keys, so
    /// head-per-key loses nothing.
    pub fn scan(&self, prefix: &[u8]) -> Result<Vec<ScanRow>, FormatError> {
        self.scan_from(prefix, prefix)
    }

    /// AG-21 — `scan` from `start` (clamped into the prefix): the segment
    /// cursors seek to `start` (block partition + restart table), memtable
    /// heads below it are skipped, so a tail read costs O(tail), not
    /// O(prefix) — the kernel's journal replay depends on it (sf001).
    pub fn scan_from(&self, prefix: &[u8], start: &[u8]) -> Result<Vec<ScanRow>, FormatError> {
        Ok(self.merge_from(prefix, start, usize::MAX, usize::MAX)?.0)
    }

    pub fn scan_from_limit(
        &self,
        prefix: &[u8],
        start: &[u8],
        limit: usize,
    ) -> Result<Vec<ScanRow>, FormatError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // One merge sees one storage snapshot, including when tombstones
        // consume entries before the result limit is reached.
        Ok(self.merge_from(prefix, start, limit, usize::MAX)?.0)
    }

    /// Greatest live byte row under `prefix` at or before `at`. Each layer
    /// seeks backward to one candidate; a newer tombstone skips that key and
    /// repeats from the prior key. No full prefix is materialized.
    pub fn predecessor(&self, prefix: &[u8], at: &[u8]) -> Result<Option<ScanRow>, FormatError> {
        if at < prefix {
            return Ok(None);
        }
        let mut upper = at.to_vec();
        let mut inclusive = true;
        loop {
            let (segments, mut candidate) = {
                let state = self.state.read().unwrap();
                let mut candidate = state.active.predecessor_head(prefix, &upper, inclusive);
                for mem in &state.immutables {
                    candidate = candidate.max(mem.predecessor_head(prefix, &upper, inclusive));
                }
                (Arc::clone(&state.segments), candidate)
            };
            for segment in segments.iter() {
                candidate = candidate.max(segment.predecessor_key(prefix, &upper, inclusive)?);
            }
            let Some(key) = candidate else {
                return Ok(None);
            };
            if let Some(value) = self.get(&key)? {
                return Ok(Some((key, value)));
            }
            upper = key;
            inclusive = false;
        }
    }

    /// PR 11 review — one page of `prefix`: at most `limit` rows whose keys
    /// sort strictly after `after` (from the prefix start when none), the
    /// same rows `scan` gives in the same order. The segment cursors stop at
    /// the page's last row and each memtable copies at most `limit` heads,
    /// so a page's work is bounded by its rows plus the tombstones it skips,
    /// never by the prefix: a metric query walks a shared type index this way.
    pub fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<ScanRow>, FormatError> {
        let successor = |k: &[u8]| [k, &[0u8][..]].concat();
        let mut start = after.map_or_else(|| prefix.to_vec(), successor);
        let mut out = Vec::new();
        while out.len() < limit {
            let remaining = limit - out.len();
            let (rows, horizon) = self.merge_from(prefix, &start, remaining, remaining)?;
            out.extend(rows);
            // rows stopped at a memtable's last copied head: go on past it
            match horizon {
                Some(h) if out.len() < limit => start = successor(&h),
                _ => break,
            }
        }
        Ok(out)
    }

    /// The merged rows of `prefix` from `start`, at most `limit`. Each
    /// memtable copies at most `limit` heads; when one had more, rows stop at
    /// the smallest last copied key (every layer is whole up to it) and that
    /// key is returned so the caller can go on past it.
    fn merge_from(
        &self,
        prefix: &[u8],
        start: &[u8],
        limit: usize,
        mem_limit: usize,
    ) -> Result<(Vec<ScanRow>, Option<Vec<u8>>), FormatError> {
        let start = start.max(prefix);
        let end = prefix_end(prefix);
        // SE2-M12 — a k-way merge over the layer streams, oldest first
        // (segments in manifest order, immutables, active): for a key the
        // entry from the NEWEST stream holding it wins; a tombstone
        // suppresses the key. Memtable heads are collected to owned runs
        // under the guard; the segment cursors ride the arc snapshot and
        // decode one entry at a time (SegmentScan) — no whole-block Vec,
        // no BTreeMap of every prefix key, no state lock across segment I/O.
        let mut horizon: Option<Vec<u8>> = None;
        let (segs, mem_runs, act_run) = {
            let state = self.state.read().unwrap();
            let segs = Arc::clone(&state.segments);
            let mut copy = |mem: &crate::memtable::Memtable| -> Vec<MergeEntry> {
                let mut heads = mem
                    .prefix_heads_from(prefix, start)
                    .map(|(k, e)| (k.to_vec(), e.value.clone()));
                let run: Vec<MergeEntry> = heads.by_ref().take(mem_limit).collect();
                if heads.next().is_some() {
                    let last = &run.last().expect("limit > 0").0;
                    if horizon.as_ref().is_none_or(|h| last < h) {
                        horizon = Some(last.clone());
                    }
                }
                run
            };
            let mem_runs: Vec<Vec<MergeEntry>> = state.immutables.iter().map(|m| copy(m)).collect();
            let act_run = copy(&state.active);
            (segs, mem_runs, act_run)
        };
        let mut streams: Vec<ScanStream<'_>> = Vec::new();
        for seg in segs.iter() {
            streams.push(ScanStream::Seg(seg.scan_iter(start, end.as_deref())));
        }
        for run in mem_runs {
            streams.push(ScanStream::Mem(run.into_iter()));
        }
        streams.push(ScanStream::Mem(act_run.into_iter()));

        // Min-heap of (Reverse<key>, stream_idx, value) — one head per
        // stream; equal keys drain together and the max-index (newest
        // layer) entry wins.
        let mut heap: std::collections::BinaryHeap<HeapEntry> = std::collections::BinaryHeap::new();
        for (i, s) in streams.iter_mut().enumerate() {
            if let Some((k, v)) = s.next()? {
                heap.push((Reverse(k), i, v));
            }
        }
        let mut out = Vec::new();
        // R4-P1-04 — the equal-key drain resolves the winner inline:
        // stream indices only, no per-group Vec and no candidate clones.
        // Streams are pushed in age order (segments, immutables, active),
        // so the max index is the newest layer. `>=` keeps max_by_key's
        // last-max-wins parity for the same-stream duplicate-key edge case.
        let mut run: Vec<usize> = Vec::with_capacity(streams.len());
        while out.len() < limit {
            let Some((Reverse(k), i, v)) = heap.pop() else {
                break;
            };
            if horizon.as_ref().is_some_and(|h| k > *h) {
                break; // a memtable was cut before this key
            }
            run.clear();
            run.push(i);
            let mut best_i = i;
            let mut win_v = v;
            while let Some((Reverse(k2), _, _)) = heap.peek() {
                if k2.as_slice() != k.as_slice() {
                    break;
                }
                let (_, j, v) = heap.pop().expect("peeked");
                run.push(j);
                if j >= best_i {
                    best_i = j;
                    win_v = v;
                }
            }
            for &i in &run {
                if let Some((nk, nv)) = streams[i].next()? {
                    heap.push((Reverse(nk), i, nv));
                }
            }
            if let Some(v) = win_v {
                out.push((k, v));
            }
        }
        Ok((out, horizon))
    }

    /// Flush's first half, public so the visibility contract is testable:
    /// the active memtable becomes immutable (reads keep seeing it) and a
    /// fresh active takes new writes. flush() = rotate + publish.
    pub fn rotate(&self) {
        let mut state = self.state.write().unwrap();
        if state.active.is_empty() {
            return;
        }
        let fresh = std::mem::take(&mut state.active);
        state.immutables.push(Arc::new(fresh));
    }

    pub fn flush(&self) -> Result<(), FormatError> {
        flush_entry(
            &self.flush_pipe,
            &self.config,
            &self.wal,
            &self.state,
            &self.cache,
            &self.stats,
            &self.wstats,
            &self.fenced,
        )
    }

    /// P5-M38 — phase A: under a SHORT state lock, rotate the active
    /// memtable to immutable, detach the immutables, and reserve their
    /// segment ids (a concurrent compaction allocates ids under the same
    /// lock, so reservation must live here). Also captures the WAL length:
    /// writes append and apply under the same state lock, so every frame
    /// present at this capture rides the detached memtables — phase C
    /// truncates to it and no further. None = nothing to flush.
    fn flush_phase_a(
        config: &Config,
        wal: &Arc<Mutex<File>>,
        state: &Arc<RwLock<State>>,
    ) -> Result<Option<FlushPlan>, FormatError> {
        let mut state = state.write().unwrap();
        if let Some(why) = &state.flush_broken {
            return Err(FormatError::Invalid(format!(
                "an earlier flush failed while publishing ({why}): reopen the store, the WAL recovers it"
            )));
        }
        if !state.active.is_empty() {
            let fresh = std::mem::take(&mut state.active);
            state.immutables.push(Arc::new(fresh));
        }
        if state.immutables.is_empty() {
            return Ok(None);
        }
        // shared, not taken: readers keep finding these until phase C attaches their segments (the flush pipe
        // serializes flushes, so every immutable here is one no other flush is writing)
        let immutables: Vec<Arc<Memtable>> = state.immutables.clone();
        let mut segment_ids = Vec::with_capacity(immutables.len());
        for _ in 0..immutables.len() {
            let id = state.next_segment_id;
            state.next_segment_id += 1;
            segment_ids.push(id);
        }
        let wal_truncate_len = wal
            .lock()
            .unwrap()
            .metadata()
            .map_err(|e| FormatError::Io(format!("WAL length: {e}")))?
            .len();
        Ok(Some(FlushPlan {
            dir: config.dir.clone(),
            immutables,
            segment_ids,
            wal_truncate_len,
        }))
    }

    /// P5-M38 — phase B: NO state lock. Encode, write, validate and reopen
    /// the detached immutables as segments; a concurrent writer, reader or
    /// compaction proceeds while this runs. Nothing here reads or writes
    /// `state` — the build carries everything the publication needs.
    fn flush_phase_b(
        config: &Config,
        cache: &Option<Arc<BlockCache>>,
        stats: &Arc<Stats>,
        plan: FlushPlan,
    ) -> Result<FlushBuild, FormatError> {
        crash_park("AIKOQL_V2_FLUSH_IO_PARK", &plan.dir, "in_io");
        let mut new_segments = Vec::with_capacity(plan.immutables.len());
        let mut records = Vec::with_capacity(plan.immutables.len());
        let mut anchors: HashMap<ReplicaId, (u64, SegmentId, BlockId, u32)> = HashMap::new();
        let flushed = plan.immutables.clone();
        for (mem, id) in plan.immutables.into_iter().zip(plan.segment_ids) {
            let path = segment_path(&plan.dir, id);
            // SE2-M34/M39 — identity-carrying immutables become v4 blocks
            // (v3 rid per entry + the dense cadence table the placement
            // directory reads); pure byte-API ones stay v2, byte-identical
            // to M9.
            let mut writer = if mem.has_identity() {
                SegmentWriter::new_v4(config.block_target)
            } else {
                SegmentWriter::new_v2(config.block_target)
            };
            // by reference: the memtable stays readable in the state until phase C, so keys and values are copied
            // (this gives up SE2-M15's move; a read that misses or sees an older value during a flush is worse).
            // TDD-STOR-006: byte rows report replica 0, object rows their owning replica. The iteration order is
            // the memtable's own (key asc, seq asc), so the sorted-input publish consumes it directly (M29).
            for (key, seq, e) in mem.entries() {
                let (key, value, replica_id) = (key.to_vec(), e.value().cloned(), e.replica_id());
                let flags = if value.is_some() {
                    FLAG_PUT
                } else {
                    FLAG_DELETE
                };
                writer.push(SegmentEntry {
                    key,
                    value: value.unwrap_or_default(),
                    seq,
                    flags,
                    replica_id,
                });
            }
            let (file_size, checksum, seg_anchors) = writer.publish_with_anchors_sorted(&path)?;
            // One flushed replica may span several immutables (rotates
            // between writes): the max-seq anchor across ALL segments this
            // flush writes wins.
            for a in seg_anchors {
                let slot = (a.seq, SegmentId(id), a.block_id, a.entry_offset);
                match anchors.get(&a.replica_id) {
                    Some(&(best_seq, ..)) if best_seq >= a.seq => {}
                    _ => {
                        anchors.insert(a.replica_id, slot);
                    }
                }
            }
            let reader = SegmentReader::open_with(&path, cache.clone(), Some(Arc::clone(stats)))?;
            records.push(SegmentRecord {
                segment_id: id,
                level: 0,
                key_min: reader.key_min().to_vec(),
                key_max: reader.key_max().to_vec(),
                seq_lo: reader.seq_lo(),
                seq_hi: reader.seq_hi(),
                record_count: reader.entry_count(),
                file_size,
                checksum,
            });
            new_segments.push(Arc::new(reader));
        }
        Ok(FlushBuild {
            new_segments,
            records,
            anchors,
            flushed,
        })
    }
    /// P5-M38 — phase C: a SHORT generation-checked publication lock.
    /// Everything reads `state` fresh under this lock — a compaction that
    /// completed while this flush was in phase B is already in the state
    /// and rides this manifest, never overwritten. Publication order
    /// (every crash window recoverable — see module doc): segment files
    /// (phase B) → directory logs → manifest → CURRENT → WAL truncate →
    /// readers attach → checkpoint.
    fn flush_phase_c(
        config: &Config,
        wal: &Arc<Mutex<File>>,
        state: &Arc<RwLock<State>>,
        wstats: &Arc<WriteStats>,
        build: FlushBuild,
        wal_truncate_len: u64,
    ) -> Result<(), FormatError> {
        let mut guard = state.write().unwrap();
        let r =
            Self::flush_phase_c_locked(config, wal, &mut guard, wstats, build, wal_truncate_len);
        if let Err(e) = &r {
            // marked before the lock is let go: a commit waiting on it sees the mark and refuses
            guard.flush_broken = Some(e.to_string());
        }
        r
    }

    fn flush_phase_c_locked(
        config: &Config,
        wal: &Arc<Mutex<File>>,
        state: &mut State,
        wstats: &Arc<WriteStats>,
        build: FlushBuild,
        wal_truncate_len: u64,
    ) -> Result<(), FormatError> {
        let FlushBuild {
            new_segments,
            records,
            anchors,
            flushed,
        } = build;
        // P5-M40 — flushes publish L0 only: fold the records into the
        // authoritative backlog (O(flushed), never O(all segments)).
        state.l0_count += records.len();
        state.l0_bytes += records.iter().map(|r| r.file_size).sum::<u64>();
        let previous_segment_count = state.segment_records.len();
        state.segment_records.extend(records);
        // SE2-M34 — every flushed replica publishes its Segment placement
        // in the SAME window as its segment (the §23 order): the anchor is
        // the replica's max-seq entry location, the record's generation
        // fresh (§32: a move IS a new generation).
        // SE2-M35 — deterministic generation order: identical workloads
        // must allocate identical generations (the crash-pin replays and
        // any future cross-node comparison compare them).
        let mut ordered_anchors: Vec<_> = anchors.into_iter().collect();
        ordered_anchors.sort_by_key(|&(rid, _)| rid);
        for (rid, (_seq, segment_id, block_id, entry_offset)) in ordered_anchors {
            let pgen = state.next_placement_generation;
            state.next_placement_generation += 1;
            let placement = Placement::Segment(PhysicalLocation {
                segment_id,
                block_id,
                entry_offset,
                generation: pgen,
            });
            merge_placement(&mut state.placements, rid, placement)?;
            state
                .pending_placements
                .push(PlacementRecord { rid, placement });
        }
        state.generation += 1;
        // SE2-M30/M32 — the pending identity/replica/placement deltas
        // publish in the SAME window as the segments they accompany,
        // before the manifest names the generation (the §23 order): a
        // crash before CURRENT leaves orphan logs + the full WAL (replay
        // rebuilds — the merge rules are idempotent), a crash after
        // CURRENT re-applies identical records from both. A generation
        // with no directory work publishes no log — gaps are normal.
        if !state.pending_identity.is_empty() {
            let log = IdentityLog {
                format_version: FORMAT_VERSION,
                generation: state.generation,
                records: std::mem::take(&mut state.pending_identity),
            };
            // SE2-M40 — the checkpoint trigger's budget.
            state.bytes_since_checkpoint += log.encoded_len() as u64;
            IdentityLog::publish(&identity_log_path(&config.dir, state.generation), &log)?;
            state.identity_floor = state.generation; // PR6-002
            state.identity_chain = chain_extend(state.identity_chain, state.generation);
            // PR6-R2-002
        }
        if !state.pending_replicas.is_empty() {
            let log = ReplicaLog {
                format_version: FORMAT_VERSION,
                generation: state.generation,
                records: std::mem::take(&mut state.pending_replicas),
            };
            state.bytes_since_checkpoint += log.encoded_len() as u64;
            ReplicaLog::publish(&replica_log_path(&config.dir, state.generation), &log)?;
            state.replica_floor = state.generation; // PR6-002
            state.replica_chain = chain_extend(state.replica_chain, state.generation);
            // PR6-R2-002
        }
        if !state.pending_placements.is_empty() {
            let log = PlacementLog {
                format_version: FORMAT_VERSION,
                generation: state.generation,
                records: std::mem::take(&mut state.pending_placements),
            };
            state.bytes_since_checkpoint += log.encoded_len() as u64;
            PlacementLog::publish(&placement_log_path(&config.dir, state.generation), &log)?;
            state.placement_floor = state.generation; // PR6-002
            state.placement_chain = chain_extend(state.placement_chain, state.generation);
            // PR6-R2-002
        }
        crash_park("AIKOQL_V2_FLUSH_PARK", &config.dir, "after_identity");
        let manifest = Manifest {
            format_version: FORMAT_VERSION,
            generation: state.generation,
            segments: state.segment_records.clone(),
            wal_ids: vec![],
            identity_floor: state.identity_floor,
            replica_floor: state.replica_floor,
            placement_floor: state.placement_floor,
            identity_chain: state.identity_chain, // PR6-R2-002
            replica_chain: state.replica_chain,
            placement_chain: state.placement_chain,
        };
        // P4-M3 — debug builds refuse to publish impossible metadata
        // (before the manifest lands, not after: the same check, earlier).
        #[cfg(debug_assertions)]
        validate_manifest(&manifest, &config.dir)?;
        Manifest::publish(&manifest_path(&config.dir, state.generation), &manifest)?;
        Current::publish(
            &config.dir.join("CURRENT"),
            &Current::new(state.current_version, state.generation),
        )?;
        {
            let mut wal = wal.lock().unwrap();
            // P5-M38 — the truncate keeps exactly the UNCOVERED frames: a
            // write can append and apply between A and C (its data lands
            // in the NEW active memtable), and dropping its frame would
            // destroy an acked write on the next crash. Everything before
            // the phase-A capture rides the published segments, so the
            // tail is saved, the file reset, and the tail re-appended —
            // replay sees exactly the frames no segment covers. ponytail:
            // the tail copy is the writes interleaved into B's I/O window;
            // a WAL base-offset in the manifest replaces it if that
            // volume ever dominates.
            let now = wal
                .metadata()
                .map_err(|e| FormatError::Io(format!("WAL length: {e}")))?
                .len();
            let tail = if now > wal_truncate_len {
                let mut buf = vec![0u8; (now - wal_truncate_len) as usize];
                wal.seek(SeekFrom::Start(wal_truncate_len))
                    .map_err(|e| FormatError::Io(format!("WAL tail seek: {e}")))?;
                wal.read_exact(&mut buf)
                    .map_err(|e| FormatError::Io(format!("WAL tail read: {e}")))?;
                buf
            } else {
                Vec::new()
            };
            // MRFC-0080 R1 — archive the covered prefix BEFORE it is
            // truncated: a crash between the two leaves the frames in both
            // places, and log_since dedups by seq.
            // shortcut: the copy runs under the wal lock (writers wait one
            // memtable's WAL bytes); move it to phase B if that shows up.
            if config.retain_log && wal_truncate_len > 0 {
                let mut covered = vec![0u8; wal_truncate_len as usize];
                wal.seek(SeekFrom::Start(0))
                    .map_err(|e| FormatError::Io(format!("WAL archive seek: {e}")))?;
                wal.read_exact(&mut covered)
                    .map_err(|e| FormatError::Io(format!("WAL archive read: {e}")))?;
                let first = crate::wal::decode_frame(&covered)?.0.seq;
                publish_atomic(&rlog_path(&config.dir, first), &covered)?;
            }
            wal.set_len(0)
                .map_err(|e| FormatError::Io(format!("WAL truncate: {e}")))?;
            if !tail.is_empty() {
                wal.seek(SeekFrom::Start(0))
                    .map_err(|e| FormatError::Io(format!("WAL reset seek: {e}")))?;
                wal.write_all(&tail)
                    .map_err(|e| FormatError::Io(format!("WAL tail re-append: {e}")))?;
            }
            wal.sync_all()
                .map_err(|e| FormatError::Io(format!("WAL sync: {e}")))?;
        }
        // make_mut: in-flight gets holding a clone keep their snapshot —
        // the new segments land in the fresh vec only.
        Arc::make_mut(&mut state.segments).extend(new_segments);
        for i in previous_segment_count..state.segment_records.len() {
            let segment_id = state.segment_records[i].segment_id;
            state.segment_positions.insert(segment_id, i);
        }
        // in the same lock as the attach: the flushed memtables leave only now (a rotate behind them stays)
        state
            .immutables
            .retain(|m| !flushed.iter().any(|f| Arc::ptr_eq(f, m)));
        // SE2-M40 — the checkpoint rides AFTER CURRENT (it adds no crash
        // state — see checkpoint.rs): the flush that crossed the trigger
        // publishes the live directories and prunes the subsumed history.
        if config.checkpoint_bytes > 0
            && state.bytes_since_checkpoint >= config.checkpoint_bytes as u64
        {
            Self::write_checkpoint(config, state, wstats)?;
        }
        Ok(())
    }

    /// SE2-M4 — L0 → L1 compaction: merge ALL segments (L0 + L1) into one
    /// L1 segment, per key only the newest entry survives, a tombstone
    /// drops the key (L1 is the bottom level). Synchronous — deterministic
    /// correctness over a background thread, the doc's own call for flush;
    /// a trigger threshold arrives when measurements justify one.
    /// Publication order mirrors flush (segment → manifest → CURRENT →
    /// delete obsolete) so every crash window recovers the SAME logical
    /// state — compaction is state-preserving. Memtables are not
    /// compaction material: they are newer than every segment and read
    /// first anyway.
    pub fn compact(&self) -> Result<CompactStats, FormatError> {
        // PR#2 review SE-05: with write(&self), two callers can pass
        // maybe_compact's trigger check concurrently and both merge.
        // compact_with serializes them on the state lock; this pre-check
        // skips the common redundant single-segment re-merge. Advisory, not
        // atomic — missing it costs one redundant merge, never correctness —
        // so the policy path (compact_with on a single segment is a caller's
        // explicit request) keeps its own is_empty guard.
        if self.state.read().unwrap().segments.len() <= 1 {
            return Ok(CompactStats::default());
        }
        self.compact_with(&KeepAll)
    }

    /// AK-7 — delete the obsolete segments a snapshot pin kept alive through a compaction; returns how many remain
    /// (still pinned, or a deletion that failed).
    pub fn remove_pin_skipped(&self) -> Result<usize, FormatError> {
        let mut st = self.state.write().unwrap();
        let mut left = Vec::new();
        for p in std::mem::take(&mut st.pin_skipped) {
            let pinned = p
                .file_name()
                .is_some_and(|n| st.snapshot_pins.contains(n.to_string_lossy().as_ref()));
            if pinned {
                left.push(p);
                continue;
            }
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!(
                        "aikoql-v2: obsolete segment {} not removed: {e}",
                        p.display()
                    );
                    left.push(p);
                }
            }
        }
        let n = left.len();
        st.pin_skipped = left;
        Ok(n)
    }

    /// Compact with a retention policy (SE2-M5): KEEP/DROP/ARCHIVE per
    /// key class. The policy is an input — the caller asserts which rows
    /// are genuinely obsolete (superseded heads, tombstoned keys); the
    /// engine stays key-space-generic. ARCHIVE rows land in
    /// `archive/ARCHIVE-{id:06}.seg` and leave the live key space.
    /// SE2-M35 — Segment-placed replicas relocate with the merge (design
    /// §21–25): the relocation set names each one's new home (the
    /// surviving max-seq entry's anchor, or Retired when nothing of it
    /// survived the live key space), the placement log publishes in the
    /// §23 window before the manifest, and the in-memory placements swap
    /// only after CURRENT.
    pub fn compact_with(&self, policy: &dyn RetentionPolicy) -> Result<CompactStats, FormatError> {
        compact_impl(
            &self.config,
            &self.state,
            &self.cache,
            &self.stats,
            &self.wstats,
            policy,
        )
    }

    /// SE2-M40 — the checkpoint publication protocol (review P0-2):
    /// publish (atomic, staged for the crash matrix) → VERIFY by reading
    /// the file back → prune the subsumed delta history and older
    /// checkpoints. Runs inside the state lock at the end of the flush or
    /// compaction that crossed the trigger, at the CURRENT generation.
    fn write_checkpoint(
        config: &Config,
        state: &mut State,
        wstats: &Arc<WriteStats>,
    ) -> Result<(), FormatError> {
        let ckp_t = Instant::now();
        let checkpoint = DirectoryCheckpoint::from_state(
            state.generation,
            &state.identity,
            &state.replicas,
            &state.placements,
            state.next_logical_id,
            state.next_replica_id,
            state.next_placement_generation,
            state.identity_chain, // PR6-R2-002
            state.replica_chain,
            state.placement_chain,
        );
        let path = checkpoint_path(&config.dir, state.generation);
        // P4-M6 — the streamed publish (no encoded buffer; same staging
        // protocol and crash parks — cps001 pins the bytes, ckp004/cps002
        // the windows).
        DirectoryCheckpoint::publish_staged_streamed(&path, &checkpoint, Some("CHECKPOINT"))?;
        // Verify publication before anything depends on it: the history is
        // only pruned after the checkpoint proves decodable.
        let read_back = DirectoryCheckpoint::read(&path)?;
        if read_back != checkpoint {
            return Err(FormatError::Corrupt(
                "checkpoint read-back differs from the published bytes".into(),
            ));
        }
        crash_park("AIKOQL_V2_CKP_PARK", &config.dir, "after_checkpoint");
        prune_deltas_before(&config.dir, state.generation, &state.snapshot_pins)?;
        crash_park("AIKOQL_V2_CKP_PARK", &config.dir, "after_prune");
        state.bytes_since_checkpoint = 0;
        // P3-M2 — a published+verified checkpoint counts; a failed one (the
        // error paths above) doesn't.
        wstats.checkpoint_count.fetch_add(1, Ordering::Relaxed);
        wstats
            .checkpoint_latency_us
            .fetch_add(ckp_t.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(())
    }
}

/// P5-M39 — the merge staging namespace: a child of the data dir (same
/// volume, so the C-phase renames are directory moves). Per-process
/// nonce so concurrent merges never share a namespace.
static COMPACT_STAGING_NONCE: AtomicU64 = AtomicU64::new(0);

fn staging_dir(dir: &Path) -> PathBuf {
    dir.join(format!(
        ".compact-staging-{}-{}",
        std::process::id(),
        COMPACT_STAGING_NONCE.fetch_add(1, Ordering::Relaxed)
    ))
}

/// P5-M39 — removes the merge staging directory on every exit (success
/// leaves it empty after the renames; errors and stale discards leave
/// the staged files for the sweep). Best-effort: a leftover is also
/// swept at the next open.
struct StagingCleanup(PathBuf);

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// P5-M39 — best-effort removal of merge staging directories a crash
/// left behind. Nothing references them — the manifest never names
/// staged files — so the sweep is cosmetic hygiene, not recovery.
fn sweep_compact_staging(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".compact-staging-") && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The merge body shared by the synchronous `compact_with` and the
/// background compactor (P3-M8) — free of `self` so both run the exact
/// same publication protocol (segment → manifest → CURRENT → delete
/// obsolete, the flush mirror; every crash park in between).
///
/// P5-M39 (R4-P0-02) — the A/B/C split (the flush split's mirror):
/// A short lock captures the input set, the publication generation and
/// the id base, and stages a merge namespace. B runs the merge UNLOCKED
/// into the staging directory — the merge's output chunk count is
/// unknowable before merging, so its ids cannot be reserved at A; a
/// flush interleaved between A and C would otherwise collide on the
/// same segment ids. C re-checks the generation: moved since A means a
/// flush interleaved — discard the staged output, publish nothing
/// (never publish a stale snapshot; the caller re-evaluates the gates
/// and re-merges the CURRENT segments). Fresh: allocate real ids under
/// the C lock, rename the staged files into the real namespace, remap
/// the chunk and relocation SegmentIds, and run the publication tail.
#[allow(clippy::too_many_arguments)] // same handle-set mirror as committer_loop
fn compact_impl(
    config: &Config,
    state: &Arc<RwLock<State>>,
    cache: &Option<Arc<BlockCache>>,
    stats: &Arc<Stats>,
    wstats: &Arc<WriteStats>,
    policy: &dyn RetentionPolicy,
) -> Result<CompactStats, FormatError> {
    let compact_t = Instant::now();

    enum CompactOutcome {
        Failed,
        Noop,
        Stale,
        Committed,
    }
    struct CompactAttemptGuard<'a> {
        wstats: &'a WriteStats,
        input_l0_bytes: u64,
        input_l1_bytes: u64,
        live_bytes: u64,
        archive_bytes: u64,
        outcome: CompactOutcome,
    }
    impl Drop for CompactAttemptGuard<'_> {
        fn drop(&mut self) {
            self.wstats.compact_attempts.fetch_add(1, Ordering::Relaxed);
            self.wstats
                .compact_input_l0_bytes
                .fetch_add(self.input_l0_bytes, Ordering::Relaxed);
            self.wstats
                .compact_input_l1_bytes
                .fetch_add(self.input_l1_bytes, Ordering::Relaxed);
            match self.outcome {
                CompactOutcome::Committed => {
                    self.wstats
                        .compact_outputs_committed
                        .fetch_add(1, Ordering::Relaxed);
                    self.wstats
                        .compact_live_bytes
                        .fetch_add(self.live_bytes, Ordering::Relaxed);
                    self.wstats
                        .compact_archive_bytes
                        .fetch_add(self.archive_bytes, Ordering::Relaxed);
                }
                CompactOutcome::Stale => {
                    self.wstats
                        .compact_outputs_stale
                        .fetch_add(1, Ordering::Relaxed);
                    self.wstats.compact_discard_bytes.fetch_add(
                        self.live_bytes.saturating_add(self.archive_bytes),
                        Ordering::Relaxed,
                    );
                }
                CompactOutcome::Failed => {
                    self.wstats
                        .compact_outputs_failed
                        .fetch_add(1, Ordering::Relaxed);
                    self.wstats.compact_discard_bytes.fetch_add(
                        self.live_bytes.saturating_add(self.archive_bytes),
                        Ordering::Relaxed,
                    );
                }
                CompactOutcome::Noop => {
                    self.wstats
                        .compact_outputs_noop
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
    let mut attempt = CompactAttemptGuard {
        wstats,
        input_l0_bytes: 0,
        input_l1_bytes: 0,
        live_bytes: 0,
        archive_bytes: 0,
        outcome: CompactOutcome::Failed,
    };

    // ---- phase A — the short capture lock -------------------------------
    let a_t = Instant::now();
    let (inputs, generation, staging, next_id) = {
        let st = state.read().unwrap();
        if st.segments.is_empty() {
            attempt.outcome = CompactOutcome::Noop;
            return Ok(CompactStats::default());
        }
        // P2-12 (LLD §7): accumulate input bytes from in-memory manifest records (no file I/O).
        for rec in &st.segment_records {
            if rec.level == 0 {
                attempt.input_l0_bytes = attempt.input_l0_bytes.saturating_add(rec.file_size);
            } else {
                attempt.input_l1_bytes = attempt.input_l1_bytes.saturating_add(rec.file_size);
            }
        }
        let staging = staging_dir(&config.dir);
        std::fs::create_dir_all(&staging).map_err(|e| {
            FormatError::Io(format!(
                "create merge staging dir {}: {e}",
                staging.display()
            ))
        })?;
        (
            Arc::clone(&st.segments),
            st.generation,
            staging,
            st.next_segment_id,
        )
    };
    let hold_a = a_t.elapsed().as_nanos() as u64;
    // P5-M39 — every exit removes the staging directory (success leaves
    // it empty after the renames; errors and the stale discard leave the
    // staged files for the sweep).
    let _cleanup = StagingCleanup(staging.clone());

    // ---- phase B — the merge, UNLOCKED ----------------------------------
    let b_t = Instant::now();
    crash_park("AIKOQL_V2_COMPACT_PARK", &config.dir, "in_io");
    // The ids the merge draws here are staging placeholders — the chunk
    // count is unknown at A, so real ids are only drawn under the C lock
    // (below), where a flush cannot interleave.
    let mut next_id = next_id;
    let attach = SegmentAttach {
        cache: cache.clone(),
        stats: Some(Arc::clone(stats)),
    };
    let (stats, chunks, relocations) = merge(
        &inputs,
        config.block_target,
        config.merge_chunk_bytes,
        &staging,
        &mut next_id,
        policy,
        &attach,
    )?;
    // P2-12 (LLD §7): finalized live file sizes come straight from merge() (no extra I/O);
    // archive staging sizes come from metadata when any archive chunk was emitted.
    for chunk in &chunks {
        attempt.live_bytes = attempt.live_bytes.saturating_add((chunk.1).1);
    }
    let staged_archive_dir = staging.join("archive");
    if staged_archive_dir.is_dir() {
        if let Ok(rd) = std::fs::read_dir(&staged_archive_dir) {
            for ent in rd.flatten() {
                if let Ok(meta) = ent.metadata() {
                    attempt.archive_bytes = attempt.archive_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    crash_park("AIKOQL_V2_COMPACT_PARK", &config.dir, "after_segment");
    let io = b_t.elapsed().as_nanos() as u64;

    // ---- phase C — the generation-checked publish ------------------------
    let c_t = Instant::now();
    let mut st = state.write().unwrap();
    if st.generation != generation {
        // P5-M39 — a flush interleaved since A: the inputs this merge
        // consumed no longer describe the current segment set. Publish
        // nothing; the staged files die with the cleanup guard.
        let hold_c = c_t.elapsed().as_nanos() as u64;
        drop(st);
        wstats
            .compact_state_lock_hold_ns
            .fetch_add(hold_a + hold_c, Ordering::Relaxed);
        wstats
            .compact_total_ns
            .fetch_add(compact_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        wstats.compact_io_ns.fetch_add(io, Ordering::Relaxed);
        attempt.outcome = CompactOutcome::Stale;
        let mut stats = stats;
        stats.stale = true;
        return Ok(stats);
    }
    // Fresh: allocate real ids under the lock and rename the staged files
    // into the real namespace (same volume — the staging dir is a child
    // of the data dir, so the renames are directory moves; the open
    // readers stay valid — their handles were opened with share-delete).
    let mut remap: HashMap<u64, u64> = HashMap::new();
    let mut chunks = chunks;
    for chunk in &mut chunks {
        let new_id = st.next_segment_id;
        st.next_segment_id += 1;
        let old_path = segment_path(&staging, chunk.0);
        let new_path = segment_path(&config.dir, new_id);
        std::fs::rename(&old_path, &new_path).map_err(|e| {
            FormatError::Io(format!(
                "rename staged segment {} -> {}: {e}",
                old_path.display(),
                new_path.display()
            ))
        })?;
        remap.insert(chunk.0, new_id);
        chunk.0 = new_id;
    }
    // The archived rows ride the same namespace: one fresh id per archive
    // id (multi-chunk archives share theirs), every chunk file follows.
    let archive_staging = staging.join("archive");
    if archive_staging.is_dir() {
        let archive_dir = config.dir.join("archive");
        std::fs::create_dir_all(&archive_dir).map_err(|e| {
            FormatError::Io(format!("create archive dir {}: {e}", archive_dir.display()))
        })?;
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&archive_staging)
            .map_err(|e| {
                FormatError::Io(format!(
                    "read merge staging archive {}: {e}",
                    archive_staging.display()
                ))
            })?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<_, _>>()
            .map_err(|e| FormatError::Io(format!("scan merge staging archive: {e}")))?;
        paths.sort(); // deterministic id assignment across runs
        for path in paths {
            let name = path
                .file_name()
                .expect("read_dir entry has a file name")
                .to_string_lossy();
            let digits: String = name
                .strip_prefix("ARCHIVE-")
                .and_then(|rest| {
                    let end = rest
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(rest.len());
                    (end > 0).then(|| rest[..end].to_string())
                })
                .ok_or_else(|| {
                    FormatError::Corrupt(format!("staging archive name not ARCHIVE-{{id}}: {name}"))
                })?;
            let old_id: u64 = digits.parse().map_err(|_| {
                FormatError::Corrupt(format!("staging archive id not numeric: {digits}"))
            })?;
            let new_id = *remap.entry(old_id).or_insert_with(|| {
                let id = st.next_segment_id;
                st.next_segment_id += 1;
                id
            });
            let new_name = name.replacen(
                &format!("ARCHIVE-{old_id:06}"),
                &format!("ARCHIVE-{new_id:06}"),
                1,
            );
            let target = archive_dir.join(new_name.as_str());
            std::fs::rename(&path, &target).map_err(|e| {
                FormatError::Io(format!(
                    "rename staged archive {} -> {}: {e}",
                    path.display(),
                    target.display()
                ))
            })?;
        }
    }
    // The relocation set names the staged chunk ids — remap them to the
    // real ones before any placement record is drawn.
    let mut relocations = relocations;
    for loc in relocations.values_mut() {
        let Some((sid, _, _)) = loc else { continue };
        let new_id = *remap.get(&sid.0).ok_or_else(|| {
            FormatError::Corrupt(format!(
                "relocation names a staged segment id {} the remap lacks",
                sid.0
            ))
        })?;
        *sid = SegmentId(new_id);
    }

    // SE2-M35 — every Segment-placed replica relocates: a fresh §25
    // generation per move, the relocation set's anchor as the new home,
    // Retired when the merge dropped the replica's last live entry.
    // Memtable-placed replicas keep theirs — the next flush moves them.
    // SE2-M39 — the pending records (placement flips a put produced
    // after the last flush) publish in THIS window too: the compaction
    // removes the input segments from the manifest, and a flip whose
    // last LOGGED record named one of them would otherwise resurrect a
    // dangling Segment placement on reopen (M35: no surviving record
    // may reference a removed segment). The flip's generation predates
    // the relocation draws (one allocator), so the order never matters.
    let mut placement_records: Vec<PlacementRecord> = std::mem::take(&mut st.pending_placements);
    let mut segment_rids: Vec<ReplicaId> = st
        .placements
        .iter()
        .filter_map(|(&rid, p)| matches!(p, Placement::Segment(_)).then_some(rid))
        .collect();
    // SE2-M35 — sorted, so the fresh generations assign deterministically.
    segment_rids.sort_unstable();
    for rid in segment_rids {
        let pgen = st.next_placement_generation;
        st.next_placement_generation += 1;
        let relocated = match relocations.get(&rid) {
            Some(Some(loc)) => Placement::Segment(PhysicalLocation {
                segment_id: loc.0,
                block_id: loc.1,
                entry_offset: loc.2,
                generation: pgen,
            }),
            Some(None) => Placement::Retired { generation: pgen },
            // Fail closed: the merge saw every entry of every input
            // segment, so a Segment-placed replica missing from the set
            // means the placement predates the input — never relocate
            // what cannot be proven.
            None => {
                return Err(FormatError::Corrupt(format!(
                    "segment-placed replica {rid:?} absent from the relocation set"
                )))
            }
        };
        placement_records.push(PlacementRecord {
            rid,
            placement: relocated,
        });
    }

    let old_paths: Vec<PathBuf> = st
        .segment_records
        .iter()
        .map(|r| segment_path(&config.dir, r.segment_id))
        .collect();
    let mut new_records = Vec::new();
    let mut new_segments = Vec::new();
    for (segment_id, (reader, file_size, checksum), _anchors) in chunks {
        new_records.push(SegmentRecord {
            segment_id,
            level: 1,
            key_min: reader.key_min().to_vec(),
            key_max: reader.key_max().to_vec(),
            seq_lo: reader.seq_lo(),
            seq_hi: reader.seq_hi(),
            record_count: reader.entry_count(),
            file_size,
            checksum,
        });
        new_segments.push(Arc::new(reader));
    }
    st.generation += 1;
    // SE2-M35 — the relocation records publish at the NEW generation,
    // before the manifest names it (the §23 order, mirroring flush):
    // state-C — log durable, manifest not — keeps the old placements
    // authoritative (the new log is an orphan past CURRENT), state-D
    // applies them on reopen. A compaction that relocated nothing and
    // drained no pending records publishes no log — gaps are normal.
    if !placement_records.is_empty() {
        let log = PlacementLog {
            format_version: FORMAT_VERSION,
            generation: st.generation,
            records: placement_records.clone(),
        };
        // SE2-M40 — the checkpoint trigger's budget.
        st.bytes_since_checkpoint += log.encoded_len() as u64;
        // SE2-M36 — staged: the §38 LOCATION windows park inside.
        PlacementLog::publish_staged(
            &placement_log_path(&config.dir, st.generation),
            &log,
            Some("LOCATION"),
        )?;
        st.placement_floor = st.generation; // PR6-002
        st.placement_chain = chain_extend(st.placement_chain, st.generation);
        // PR6-R2-002
    }
    crash_park("AIKOQL_V2_COMPACT_PARK", &config.dir, "after_location");
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        generation: st.generation,
        segments: new_records.clone(),
        wal_ids: vec![],
        identity_floor: st.identity_floor,
        replica_floor: st.replica_floor,
        placement_floor: st.placement_floor,
        identity_chain: st.identity_chain, // PR6-R2-002
        replica_chain: st.replica_chain,
        placement_chain: st.placement_chain,
    };
    // P4-M3 — debug builds refuse to publish impossible metadata.
    #[cfg(debug_assertions)]
    validate_manifest(&manifest, &config.dir)?;
    // SE2-M36 — staged: the §38 MANIFEST windows park inside.
    Manifest::publish_staged(
        &manifest_path(&config.dir, st.generation),
        &manifest,
        Some("MANIFEST"),
    )?;
    crash_park("AIKOQL_V2_COMPACT_PARK", &config.dir, "after_manifest");
    Current::publish(
        &config.dir.join("CURRENT"),
        &Current::new(st.current_version, st.generation),
    )?;
    attempt.outcome = CompactOutcome::Committed;
    crash_park("AIKOQL_V2_PLACE_PARK", &config.dir, "FAIL_AFTER_PUBLISH");
    crash_park("AIKOQL_V2_COMPACT_PARK", &config.dir, "after_current");

    // Swap readers before deleting: handles open with share-delete, so
    // Windows marks the files delete-pending and any reader that still
    // references an obsolete segment keeps its data alive (the
    // Arc<Segment> lifetime guarantee, via the OS).
    st.segments = Arc::new(new_segments);
    st.segment_positions = new_records
        .iter()
        .enumerate()
        .map(|(i, rec)| (rec.segment_id, i))
        .collect();
    st.l1_routed_prefix = routed_l1_prefix(&new_records);
    st.segment_records = new_records;
    // P5-M40 — recompute the authoritative backlog (O(segments) once per
    // merge, never per write). Same scan_l0 code the debug validator
    // runs, so the lba002 parity holds by construction.
    let (l0_count, l0_bytes, l1_bytes) = scan_l0(&st.segment_records);
    st.l0_count = l0_count;
    st.l0_bytes = l0_bytes;
    st.l1_bytes = l1_bytes;
    for rec in &placement_records {
        // Infallible in practice — the records carry fresh generations —
        // but the gate stays the one path in.
        merge_placement(&mut st.placements, rec.rid, rec.placement)?;
    }
    for p in &old_paths {
        // P5-M33 — a running snapshot's pinned segments survive: the
        // deletion skips pinned names (the snapshot's lock-free copies
        // still need them; the leftover files are the tolerated class).
        if p.file_name()
            .is_some_and(|n| st.snapshot_pins.contains(n.to_string_lossy().as_ref()))
        {
            st.pin_skipped.push(p.clone());
            continue;
        }
        if let Err(e) = std::fs::remove_file(p) {
            // Not fatal: the segment is unreferenced — a leftover is
            // reported and ignored at the next open.
            eprintln!(
                "aikoql-v2: obsolete segment {} not removed: {e}",
                p.display()
            );
        }
    }
    // SE2-M40 — the relocation log's bytes count toward the trigger;
    // a compaction-heavy workload checkpoints without any flush.
    if config.checkpoint_bytes > 0 && st.bytes_since_checkpoint >= config.checkpoint_bytes as u64 {
        Db::write_checkpoint(config, &mut st, wstats)?;
    }
    // P3-M2 — the merge drained L0 into L1: the backlog gauges drop to
    // zero here (the maybe_compact scan would have refreshed them on
    // the next write anyway — this keeps the admin view current).
    wstats
        .compaction_pending_segments
        .store(0, Ordering::Relaxed);
    wstats.compaction_backlog_bytes.store(0, Ordering::Relaxed);
    wstats.last_compaction_ms.store(
        crate::stats::merge_wall_ms(compact_t.elapsed()),
        Ordering::Relaxed,
    );
    // P5-M39 — the lock-scope windows (the flush split's mirror): hold
    // = A + C, io = B, publish = C — disjoint slices of the total wall,
    // so hold + io ≤ total holds structurally.
    let publish = c_t.elapsed().as_nanos() as u64;
    wstats
        .compact_total_ns
        .fetch_add(compact_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    wstats
        .compact_state_lock_hold_ns
        .fetch_add(hold_a + publish, Ordering::Relaxed);
    wstats.compact_io_ns.fetch_add(io, Ordering::Relaxed);
    wstats
        .compact_publish_ns
        .fetch_add(publish, Ordering::Relaxed);
    Ok(stats)
}

/// Route only a sorted L1 prefix whose ranges never overlap beyond an
/// equal-key boundary. Older or unusual manifests use the full scan.
fn routed_l1_prefix(records: &[SegmentRecord]) -> Option<usize> {
    let prefix = records.iter().take_while(|r| r.level == 1).count();
    let l1 = &records[..prefix];
    let ordered = l1.iter().all(|r| r.key_min <= r.key_max)
        && l1.windows(2).all(|pair| pair[0].key_max <= pair[1].key_min);
    (ordered && records[prefix..].iter().all(|r| r.level == 0)).then_some(prefix)
}

fn l1_candidate_bounds(l1: &[Arc<SegmentReader>], key: &[u8]) -> (usize, usize) {
    let end = l1.partition_point(|seg| seg.key_min() <= key);
    let start = l1[..end].partition_point(|seg| seg.key_max() < key);
    (start, end)
}

fn key_in_segment(seg: &SegmentReader, key: &[u8]) -> bool {
    key >= seg.key_min() && key <= seg.key_max()
}

fn any_key_in_segment(seg: &SegmentReader, keys: &[&[u8]], remaining: &[usize]) -> bool {
    remaining.iter().any(|&pos| key_in_segment(seg, keys[pos]))
}

fn batch_segment_indices(
    segments: &[Arc<SegmentReader>],
    l1_routed_prefix: Option<usize>,
    keys: &[&[u8]],
    remaining: &[usize],
) -> Vec<usize> {
    let Some(prefix) = l1_routed_prefix.filter(|&p| p <= segments.len()) else {
        // SCALE-04: even when the manifest is not a sorted non-overlapping L1 prefix
        // (uncompacted L0, interleaved levels, or overlapping L1), prune segments whose
        // key range covers none of the requested keys while preserving ascending order
        // (so callers still iterate newest-first).
        return segments
            .iter()
            .enumerate()
            .filter_map(|(idx, seg)| any_key_in_segment(seg, keys, remaining).then_some(idx))
            .collect();
    };
    let l1 = &segments[..prefix];
    let mut candidates = Vec::new();
    for &pos in remaining {
        let (start, end) = l1_candidate_bounds(l1, keys[pos]);
        candidates.extend(start..end);
    }
    candidates.sort_unstable();
    candidates.dedup();
    // SCALE-04: prune trailing L0 segments that do not overlap any requested key.
    for (offset, seg) in segments[prefix..].iter().enumerate() {
        if any_key_in_segment(seg, keys, remaining) {
            candidates.push(prefix + offset);
        }
    }
    candidates
}

/// P5-M40 — the backlog recomputation, now the DEBUG VALIDATOR (the
/// write trigger reads the authoritative State counters in O(1) — this
/// function exists for `Db::debug_scan_l0` and the parity pins). One
/// loop over the records, level-split: the L0 pile (segment count,
/// total bytes) plus the L1 byte total the tier gate compares against.
fn scan_l0(records: &[SegmentRecord]) -> (usize, u64, u64) {
    let mut l0 = 0usize;
    let mut l0_bytes = 0u64;
    let mut l1_bytes = 0u64;
    for r in records {
        if r.level == 0 {
            l0 += 1;
            l0_bytes += r.file_size;
        } else {
            l1_bytes += r.file_size;
        }
    }
    (l0, l0_bytes, l1_bytes)
}

/// P3-M8 — the background compactor (the committer-thread pattern): wait
/// for a kick, re-evaluate the SAME trigger gates the write path used
/// (the scan is fresh — more flushes may have landed since the kick, and
/// merging them too is always correct), and keep merging until the gates
/// no longer hold. One merge failure records the error and clears the
/// pending flag — a doomed merge must never stall the write path's
/// backpressure wait forever. The `segments.len() > 1` floor mirrors
/// compact()'s own no-op guard so a lone segment never loops.
fn compactor_loop(
    config: Config,
    state: Arc<RwLock<State>>,
    cache: Option<Arc<BlockCache>>,
    stats: Arc<Stats>,
    wstats: Arc<WriteStats>,
    signal: Arc<CompactorSignal>,
) {
    while signal.wait_kick() {
        loop {
            if signal.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let (l0, l0_bytes, l1_bytes, len) = {
                let state = state.read().unwrap();
                // P5-M40 — the authoritative backlog; no scan on the
                // re-evaluation (the write path owns the gauges, met003).
                (
                    state.l0_count,
                    state.l0_bytes,
                    state.l1_bytes,
                    state.segments.len(),
                )
            };
            let triggered = l0 >= config.l0_compact_trigger;
            let tier_ok = config.l0_tier_ratio == 0
                || l1_bytes == 0
                || l0_bytes >= l1_bytes / config.l0_tier_ratio as u64;
            if !triggered || !tier_ok || len <= 1 {
                break;
            }
            // P5-M39 — compact_impl takes its own A/C locks; the merge
            // (B) runs unlocked, so the loop must not hold a guard here.
            match compact_impl(&config, &state, &cache, &stats, &wstats, &KeepAll) {
                Ok(_) => {}
                Err(e) => {
                    wstats
                        .compaction_error_count
                        .fetch_add(1, Ordering::Relaxed);
                    *wstats.compaction_error.lock().unwrap() = Some(format!("{e}"));
                    break;
                }
            }
        }
        signal.clear_pending();
    }
}

/// SE2-M4 crash-matrix hook: parks forever only when the env names this
/// stage, so the child-kill harness can kill the process mid-compaction
/// and pin the §25 windows. Unset in production — a no-op.
impl Drop for Db {
    fn drop(&mut self) {
        // GroupCommit mode: drop the Db's own sender so the queue
        // disconnects once every CommitWriter handle is gone, let the
        // committer commit what is still pending, and join it — a reopen
        // of the same directory must never race the old committer's last
        // group. (CommitWriter's doc spells out the drop-order rule.)
        self.queue_tx = None;
        if let Some(handle) = self.committer.take() {
            let _ = handle.join();
        }
        // P3-M8 — stop the compactor: release every waiter (a writer
        // blocked on the hard bound must not join-drop forever), wake the
        // compactor, and join it — an in-flight merge finishes first.
        self.compactor_signal.shutdown();
        if let Some(handle) = self.compactor.take() {
            let _ = handle.join();
        }
    }
}

// SE2-M36 — crash_park moved to format.rs (the staged publishers park at
// the §38 write/fsync boundaries; db-level parks share the same helper).

/// A shared writer handle (GroupCommit mode): batches submitted through
/// handles queue up and commit as groups — one fsync per group, applied
/// and acked in submission order. Clone cheaply for one handle per
/// writer thread; drop every handle before dropping the Db.
#[derive(Clone)]
pub struct CommitWriter {
    tx: mpsc::Sender<Batch>,
    /// P3-M2 — the write_queue_depth gauge: submitted-but-unacked batches.
    wstats: Arc<WriteStats>,
}

impl CommitWriter {
    /// Submit one batch and block until its group commits: the returned
    /// seq is assigned in submission order, and the ack fires only after
    /// the batch is durable (group fsync) AND visible (applied).
    pub fn write(&self, ops: &[Op]) -> Result<u64, FormatError> {
        if ops.is_empty() {
            return Err(FormatError::Invalid("empty write batch".into()));
        }
        self.wstats
            .write_queue_depth
            .fetch_add(1, Ordering::Relaxed);
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let submitted = self
            .tx
            .send((ops.to_vec(), ack_tx))
            .map_err(|_| FormatError::Io("commit queue closed".into()));
        let result = match submitted {
            Ok(()) => match ack_rx.recv() {
                Ok(result) => result,
                Err(_) => Err(FormatError::Io("commit queue closed".into())),
            },
            Err(e) => Err(e),
        };
        self.wstats
            .write_queue_depth
            .fetch_sub(1, Ordering::Relaxed);
        result
    }
}

fn batch_ops_of(b: &Batch) -> usize {
    b.0.len()
}

/// The engine's byte accounting for the cap: the sum over ops of
/// key+value bytes (a Delete carries only its key).
/// The byte successor of `prefix` — the exclusive end bound of the prefix
/// range. None when the prefix is empty or overflows (all 0xFF): the range
/// is then unbounded. Kernel keys may hold arbitrary byte values (a KOID's
/// 16 bytes are opaque), so an ASCII sentinel like b"~" would silently
/// drop high-byte keys from a full scan.
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    if prefix.is_empty() {
        return None;
    }
    let mut end = prefix.to_vec();
    for b in end.iter_mut().rev() {
        *b = b.wrapping_add(1);
        if *b != 0 {
            return Some(end);
        }
    }
    None
}

/// SE2-M12 — one scan merge stream: a lazy segment cursor or an owned run
/// of memtable heads (key asc, one entry per key, None = tombstone).
enum ScanStream<'a> {
    Seg(crate::segment::SegmentScan<'a>),
    Mem(std::vec::IntoIter<MergeEntry>),
}

/// A stream's next row: key and value (None = tombstone).
type MergeEntry = (Vec<u8>, Option<Vec<u8>>);

/// One merge heap element: reverse key (min-first), stream index, value.
type HeapEntry = (Reverse<Vec<u8>>, usize, Option<Vec<u8>>);

impl ScanStream<'_> {
    fn next(&mut self) -> Result<Option<MergeEntry>, FormatError> {
        match self {
            ScanStream::Seg(s) => match s.next() {
                Some(Ok(e)) => Ok(Some((
                    e.key,
                    if e.flags & FLAG_DELETE != 0 {
                        None
                    } else {
                        Some(e.value)
                    },
                ))),
                Some(Err(e)) => Err(e),
                None => Ok(None),
            },
            ScanStream::Mem(m) => Ok(m.next()),
        }
    }
}

fn batch_bytes_of(b: &Batch) -> usize {
    b.0.iter()
        .map(|op| match op {
            Op::Put(k, v) => k.len() + v.len(),
            Op::Delete(k) => k.len(),
            // SE2-M30/M32 — the fixed payload width (oid 16 + lid 8 +
            // rid 8 + pgen 8), for the group-cap accounting.
            Op::CreateObject { .. } => 40,
            // SE2-M33 — rid 8 + key (+ value), the §17/§18 op shape.
            Op::PutObject(_, k, v) => 8 + k.len() + v.len(),
            Op::DeleteObject(_, k) => 8 + k.len(),
        })
        .sum()
}

/// SE2-M30 — the identity/replica merge rule (§24 crash windows): an
/// identical repeat (a crash after CURRENT but before WAL truncation —
/// the record arrives from both the log and the replay) is a no-op; a
/// CONFLICTING repeat (same ObjectId, different LogicalId) fails closed —
/// exactly one authoritative mapping, never two.
fn merge_identity(
    identity: &mut HashMap<ObjectId, LogicalId>,
    oid: ObjectId,
    lid: LogicalId,
) -> Result<(), FormatError> {
    match identity.entry(oid) {
        std::collections::hash_map::Entry::Occupied(e) if *e.get() == lid => Ok(()),
        std::collections::hash_map::Entry::Occupied(e) => Err(FormatError::Corrupt(format!(
            "identity directory: ObjectId {oid} maps to both {} and {}",
            e.get().0,
            lid.0
        ))),
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert(lid);
            Ok(())
        }
    }
}

/// SE2-M30 — the replica merge rule (same §24 shape, keyed by LogicalId).
/// The MVP is single-node: a record naming any other node comes from a
/// topology this build cannot place — fail closed (the M9 policy).
fn merge_replica(
    replicas: &mut HashMap<LogicalId, ReplicaId>,
    lid: LogicalId,
    node: NodeId,
    rid: ReplicaId,
) -> Result<(), FormatError> {
    if node != LOCAL_NODE_ID {
        return Err(FormatError::Corrupt(format!(
            "replica directory: record names {node:?}, this build only knows {LOCAL_NODE_ID:?}"
        )));
    }
    match replicas.entry(lid) {
        std::collections::hash_map::Entry::Occupied(e) if *e.get() == rid => Ok(()),
        std::collections::hash_map::Entry::Occupied(e) => Err(FormatError::Corrupt(format!(
            "replica directory: LogicalId {} maps to both {} and {}",
            e.key().0,
            e.get().0,
            rid.0
        ))),
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert(rid);
            Ok(())
        }
    }
}

/// P5-M38 — phase A's output: the detached work (immutables + their
/// reserved segment ids), the store dir, and the WAL length captured
/// under the A lock — phase C truncates TO it, never to zero (frames
/// appended after the rotate belong to writes the detached memtables do
/// not cover). Nothing here borrows `state`.
struct FlushPlan {
    dir: PathBuf,
    immutables: Vec<Arc<Memtable>>,
    segment_ids: Vec<u64>,
    wal_truncate_len: u64,
}

/// P5-M38 — phase B's output: the built segments and everything the
/// publication needs (records in flush order — `zip` order).
struct FlushBuild {
    new_segments: Vec<Arc<SegmentReader>>,
    records: Vec<SegmentRecord>,
    anchors: HashMap<ReplicaId, (u64, SegmentId, BlockId, u32)>,
    /// the memtables these segments replace: phase C drops them from the state as it attaches the segments
    flushed: Vec<Arc<Memtable>>,
}

/// P5-M38 (R4-P0-01) — the flush entry point, shared by every caller
/// (Sync write() trigger, explicit flush(), the GroupCommit committer):
/// the pipe serializes flushes (one flush's phase-C WAL truncate must
/// never race another flush's unpublished phase-B segments), then A short
/// lock → B unlocked I/O → C short generation-checked publish. The
/// lock-scope counters accumulate the disjoint windows — the structural
/// invariant is hold (A+C) + io (B) ≤ total: the state lock never covers
/// segment file construction. The pipe wait is contention, not flush
/// work, so the total starts after the pipe.
#[allow(clippy::too_many_arguments)] // the committer passes pieces, not the Db
fn flush_entry(
    flush_pipe: &Arc<Mutex<()>>,
    config: &Config,
    wal: &Arc<Mutex<File>>,
    state: &Arc<RwLock<State>>,
    cache: &Option<Arc<BlockCache>>,
    stats: &Arc<Stats>,
    wstats: &Arc<WriteStats>,
    fenced: &Arc<RwLock<Option<String>>>,
) -> Result<(), FormatError> {
    let _pipe = flush_pipe.lock().unwrap_or_else(|e| e.into_inner());
    let flush_t = Instant::now();
    let a_t = Instant::now();
    let plan = Db::flush_phase_a(config, wal, state)?;
    let hold = a_t.elapsed().as_nanos() as u64;
    let Some(plan) = plan else {
        // P3-M2 — a no-op flush never gets counted.
        return Ok(());
    };
    let wal_truncate_len = plan.wal_truncate_len;
    let b_t = Instant::now();
    let build = Db::flush_phase_b(config, cache, stats, plan)?;
    let io = b_t.elapsed().as_nanos() as u64;
    let c_t = Instant::now();
    if let Err(e) = Db::flush_phase_c(config, wal, state, wstats, build, wal_truncate_len) {
        // no client write commits from now on: each would commit, then fail its flush, and the memtable could not drain
        *fenced.write().unwrap_or_else(|p| p.into_inner()) = Some(format!(
            "a flush failed while publishing ({e}): reopen the store, the WAL recovers it"
        ));
        return Err(e);
    }
    let publish = c_t.elapsed().as_nanos() as u64;
    wstats
        .flush_total_ns
        .fetch_add(flush_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    wstats
        .flush_state_lock_hold_ns
        .fetch_add(hold + publish, Ordering::Relaxed);
    wstats.flush_io_ns.fetch_add(io, Ordering::Relaxed);
    wstats
        .flush_publish_ns
        .fetch_add(publish, Ordering::Relaxed);
    // P3-M2 — the legacy pair (count + cumulative µs) rides every real
    // flush, same as before the split.
    wstats.flush_count.fetch_add(1, Ordering::Relaxed);
    wstats
        .flush_latency_us
        .fetch_add(flush_t.elapsed().as_micros() as u64, Ordering::Relaxed);
    Ok(())
}

/// An fsync error (as `FormatError::Io` words it), as opposed to a failed
/// append: the page cache is no longer trustworthy after it.
fn is_sync_failure(e: &FormatError) -> bool {
    matches!(e, FormatError::Io(m) if m.starts_with("WAL sync"))
}

/// The committer: drain the queue into groups bounded by the caps and
/// the wait window, commit each group with ONE fsync, apply, ack. Exits
/// when every sender is gone and nothing is pending.
// ponytail: 9 params mirror the Db handle set (flush_pipe added in
// P5-M38); group into a struct if a third caller appears.
#[allow(clippy::too_many_arguments)]
fn committer_loop(
    rx: mpsc::Receiver<Batch>,
    wal: Arc<Mutex<File>>,
    state: Arc<RwLock<State>>,
    flush_pipe: Arc<Mutex<()>>,
    config: Config,
    fsyncs: Arc<AtomicU64>,
    cache: Option<Arc<BlockCache>>,
    stats: Arc<Stats>,
    wstats: Arc<WriteStats>,
    fenced: Arc<RwLock<Option<String>>>,
) {
    let wait = config.max_wait_duration;
    let mut carry: Option<Batch> = None;
    // Hoisted across groups: the running counters replace the per-iteration
    // O(g²) fold (P1-02), the seqs buffer is cleared and reused (P1-03).
    let mut seqs: Vec<u64> = Vec::new();
    // PR6-R2-003 test hook, group-commit side: one-shot, consumed by the
    // first frame this committer appends (production configs never arm it).
    let mut fail_next = config.wal_fail_next;
    let mut sync_fail_next = config.wal_sync_fail_next;
    loop {
        let first = match carry.take().or_else(|| rx.recv().ok()) {
            Some(b) => b,
            None => return, // all senders dropped, nothing pending
        };
        let mut group = vec![first];
        let mut ops_n = batch_ops_of(&group[0]);
        let mut bytes_n = batch_bytes_of(&group[0]);
        let deadline = Instant::now() + wait;
        loop {
            if ops_n >= config.max_batch_ops || bytes_n >= config.max_batch_bytes {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(batch) => {
                    let o = batch_ops_of(&batch);
                    let b = batch_bytes_of(&batch);
                    if ops_n + o > config.max_batch_ops || bytes_n + b > config.max_batch_bytes {
                        carry = Some(batch); // exact fit: leads the next group
                        break;
                    }
                    ops_n += o;
                    bytes_n += b;
                    group.push(batch);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !commit_group(
            &group,
            &wal,
            &state,
            &flush_pipe,
            &config,
            &fsyncs,
            &cache,
            &stats,
            &wstats,
            &mut seqs,
            &mut fail_next,
            &mut sync_fail_next,
            &fenced,
        ) {
            // PROD-9: the WAL holds a tail this committer could neither
            // make durable nor cut back. Stop: with the queue's receiver
            // gone every later write fails at submit instead of landing
            // behind a torn frame, where replay would never reach it.
            return;
        }
    }
}

fn require_temporal_writer(state: &mut State, dir: &Path) -> Result<(), FormatError> {
    if state.current_version == FORMAT_VERSION {
        let path = dir.join("CURRENT");
        let mut current = Current::read(&path)?;
        current.format_version = TEMPORAL_WRITER_VERSION;
        // An older binary must refuse the store before a posting frame can reach the WAL.
        Current::publish_with_writer_fence(&path, &current)?;
        state.current_version = current.format_version;
    }
    Ok(())
}

/// Commit one group: assign seqs, append every frame, ONE fsync, apply,
/// ack. The append-and-apply window runs under one state write-lock,
/// exactly like Sync's write() (SE-05), so a flush can never interleave
/// it — the wal lock is never held across it either. The flush itself
/// (P5-M38) runs OUTSIDE the state lock through the flush pipe: the group
/// captures whether its apply crossed the memtable trigger, drops the
/// lock, and flushes before the acks (acked == durable AND visible).
/// Lock order is always state → wal.
#[allow(clippy::too_many_arguments)] // same handle-set mirror as committer_loop
fn commit_group(
    group: &[Batch],
    wal: &Arc<Mutex<File>>,
    state: &Arc<RwLock<State>>,
    flush_pipe: &Arc<Mutex<()>>,
    config: &Config,
    fsyncs: &Arc<AtomicU64>,
    cache: &Option<Arc<BlockCache>>,
    stats: &Arc<Stats>,
    wstats: &Arc<WriteStats>,
    seqs: &mut Vec<u64>,
    fail_next: &mut bool,
    sync_fail_next: &mut bool,
    fenced: &Arc<RwLock<Option<String>>>,
) -> bool {
    // P3-M2 — group shape (design §21): batches per group, ops per group,
    // the widest group so far.
    let group_ops: u64 = group.iter().map(|b| b.0.len() as u64).sum();
    wstats
        .group_commit_batches
        .fetch_add(group.len() as u64, Ordering::Relaxed);
    wstats
        .group_commit_ops
        .fetch_add(group_ops, Ordering::Relaxed);
    wstats
        .group_commit_max_ops
        .fetch_max(group_ops, Ordering::Relaxed);
    let mut st = state.write().unwrap();
    seqs.clear(); // capacity retained from the widest group so far
    let mut outcome: Result<(), FormatError> = Ok(());
    // P5-M38 — hoisted: the apply-if captures it under the lock, the
    // flush (outside the lock) consumes it.
    let mut need_flush = false;
    // PROD-9: what the WAL phase must give back if the group is not made
    // durable — its seqs, and every byte it appended.
    let first_seq = st.next_seq;
    let mut wal_usable = true;
    {
        let mut wal = wal.lock().unwrap();
        let group_start = wal.seek(SeekFrom::End(0));
        for (ops, _) in group {
            if let Some(why) = &st.flush_broken {
                outcome = Err(FormatError::Stale(format!(
                    "not leader: a flush failed while publishing ({why}): reopen the store, the WAL recovers it"
                )));
                break;
            }
            let seq = st.next_seq;
            st.next_seq += 1;
            seqs.push(seq);
            let frame = match encode_frame(seq, ops) {
                Ok(f) => f,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            };
            if st.current_version == FORMAT_VERSION && frame_version(ops) == TEMPORAL_WRITER_VERSION
            {
                if let Err(e) = require_temporal_writer(&mut st, &config.dir) {
                    outcome = Err(e);
                    break;
                }
            }
            if std::mem::take(fail_next) {
                outcome = Err(FormatError::Io(
                    "injected WAL append failure (wal_fail_next)".into(),
                ));
                break;
            }
            let appended = wal
                .seek(SeekFrom::End(0))
                .and_then(|_| wal.write_all(&frame));
            if let Err(e) = appended {
                outcome = Err(FormatError::Io(format!("WAL append: {e}")));
                break;
            }
            wstats
                .wal_bytes
                .fetch_add(frame.len() as u64, Ordering::Relaxed);
        }
        if outcome.is_ok() {
            let t = Instant::now();
            let synced = if std::mem::take(sync_fail_next) {
                Err("injected failure (wal_sync_fail_next)".to_string())
            } else {
                wal.sync_all().map_err(|e| e.to_string())
            };
            match synced {
                Ok(()) => record_latency_us(
                    &wstats.fsync_latency_us_buckets,
                    t.elapsed().as_micros() as u64,
                ),
                Err(e) => outcome = Err(FormatError::Io(format!("WAL sync: {e}"))),
            }
        }
        if outcome.is_err() {
            // PROD-9: nothing of this group is durable, so nothing of it
            // may stay — the same rule as the Sync path (PROD-6). The
            // seqs go back (`last_seq` never names a write that does not
            // exist, and the next group's frames are contiguous), and the
            // tail is cut back to where the group began: a torn frame left
            // in place would hide every later acked frame from replay.
            st.next_seq = first_seq;
            wal_usable = group_start.and_then(|at| wal.set_len(at)).is_ok();
            // Say why the engine stops taking writes, so `/readyz/write` and
            // the lease renewer see a committer that can no longer commit
            // instead of an opaque submit error on every later write.
            let reason = if !wal_usable {
                Some("the WAL could not be rolled back after a failed group, so the group committer stopped".to_string())
            } else if matches!(&outcome, Err(e) if is_sync_failure(e)) {
                // fsync error: the page cache past here is untrusted (PROD-6)
                Some(format!(
                    "the WAL could not be synced ({})",
                    outcome
                        .as_ref()
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_default()
                ))
            } else {
                None
            };
            if let Some(why) = reason {
                // justified: RwLock poison is unrecoverable
                *fenced.write().unwrap() = Some(why);
            }
        }
    }
    if outcome.is_ok() {
        fsyncs.fetch_add(1, Ordering::SeqCst);
    }
    crash_park("AIKOQL_V2_GROUP_PARK", &config.dir, "after_fsync");
    if outcome.is_ok() {
        for ((ops, _), seq) in group.iter().zip(seqs.iter()) {
            for op in ops {
                match op {
                    Op::Put(k, v) => st.active.apply(k.clone(), *seq, Some(v.clone())),
                    Op::Delete(k) => st.active.apply(k.clone(), *seq, None),
                    // SE2-M33 — the committer applies object ops with the
                    // same shape as Sync's write().
                    Op::PutObject(rid, k, v) => {
                        st.active
                            .apply_object(k.clone(), *seq, Some(v.clone()), *rid);
                        // SE2-M39 — the placement flip applies and pends
                        // with the row (acked == visible, the M6 rule).
                        let State {
                            placements,
                            pending_placements,
                            next_placement_generation,
                            ..
                        } = &mut *st;
                        if let Err(e) = Db::apply_object_placement(
                            placements,
                            pending_placements,
                            next_placement_generation,
                            *rid,
                        ) {
                            outcome = Err(e);
                            break;
                        }
                    }
                    Op::DeleteObject(rid, k) => {
                        st.active.apply_object(k.clone(), *seq, None, *rid);
                        let State {
                            placements,
                            pending_placements,
                            next_placement_generation,
                            ..
                        } = &mut *st;
                        if let Err(e) = Db::apply_object_placement(
                            placements,
                            pending_placements,
                            next_placement_generation,
                            *rid,
                        ) {
                            outcome = Err(e);
                            break;
                        }
                    }
                    // SE2-M30 — the same apply as Sync's write(): the ids
                    // were reserved at submit time, so the committer just
                    // merges and pends them (acked == visible).
                    Op::CreateObject {
                        oid,
                        lid,
                        rid,
                        pgen,
                    } => {
                        if let Err(e) = merge_identity(&mut st.identity, *oid, *lid) {
                            outcome = Err(e);
                            break;
                        }
                        st.pending_identity.push(IdentityRecord {
                            oid: *oid,
                            lid: *lid,
                        });
                        if let Err(e) = merge_replica(&mut st.replicas, *lid, LOCAL_NODE_ID, *rid) {
                            outcome = Err(e);
                            break;
                        }
                        st.pending_replicas.push(ReplicaRecord {
                            lid: *lid,
                            node: LOCAL_NODE_ID,
                            rid: *rid,
                        });
                        // SE2-M32 — the placement applies and pends with
                        // the identity (acked == visible, the M6 rule).
                        let placement = Placement::Memtable { generation: *pgen };
                        if let Err(e) = merge_placement(&mut st.placements, *rid, placement) {
                            outcome = Err(e);
                            break;
                        }
                        st.pending_placements.push(PlacementRecord {
                            rid: *rid,
                            placement,
                        });
                    }
                }
            }
        }
        // P5-M38 — the trigger check runs under the lock, the flush runs
        // OUTSIDE it: capture the decision, drop the guard, flush through
        // the pipe (acked == durable AND visible — the flush completes
        // before the acks), then park + ack as before. No state guard is
        // held while the pipe is acquired.
        need_flush = outcome.is_ok() && st.active.bytes() >= config.memtable_bytes;
    }
    drop(st);
    if need_flush {
        if let Err(e) = flush_entry(flush_pipe, config, wal, state, cache, stats, wstats, fenced) {
            outcome = Err(e);
        }
    }
    crash_park("AIKOQL_V2_GROUP_PARK", &config.dir, "after_apply");
    for ((_, ack_tx), seq) in group.iter().zip(seqs.iter()) {
        let _ = ack_tx.send(outcome.clone().map(|()| *seq));
    }
    crash_park("AIKOQL_V2_GROUP_PARK", &config.dir, "after_ack");
    wal_usable
}

/// SEGMENT-*.seg files the manifest does not reference. Reported and
/// ignored at open — unreferenced data; a future flush may reuse the id,
/// which is safe because nothing references the orphan.
pub fn orphan_segments(dir: &Path, manifest: &Manifest) -> Vec<u64> {
    let mut orphans = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return orphans,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = name
            .strip_prefix("SEGMENT-")
            .and_then(|s| s.strip_suffix(".seg"))
        else {
            continue;
        };
        let Ok(id) = stem.parse::<u64>() else {
            continue;
        };
        if !manifest.segments.iter().any(|r| r.segment_id == id) {
            orphans.push(id);
        }
    }
    orphans.sort_unstable();
    orphans
}

fn open_current(dir: &Path, path: &Path) -> Result<Current, FormatError> {
    match std::fs::read(path) {
        Ok(bytes) => return Current::decode(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(FormatError::Io(format!(
                "read CURRENT {}: {e}",
                path.display()
            )))
        }
    }

    // Only the files written before the first WAL is opened can prove an interrupted
    // initialization. A previously open store always has a WAL, even when it is empty.
    let current = Current::new(FORMAT_VERSION, 1);
    let genesis = Manifest {
        format_version: FORMAT_VERSION,
        generation: 1,
        segments: vec![],
        wal_ids: vec![],
        identity_floor: 0,
        replica_floor: 0,
        placement_floor: 0,
        identity_chain: 0,
        replica_chain: 0,
        placement_chain: 0,
    };
    let genesis_path = manifest_path(dir, 1);
    let genesis_name = genesis_path.file_name().unwrap().to_string_lossy();
    let genesis_staging = format!(".{genesis_name}.tmp.");
    let genesis_bytes = genesis.encode();
    let current_bytes = current.encode();
    let mut has_genesis = false;
    let mut has_staged_current = false;
    let io = |e| FormatError::Io(format!("inspect database root {}: {e}", dir.display()));
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name();
        if name == LOCK_FILE {
            continue;
        }
        let name = name.to_string_lossy();
        let (expected, allow_prefix) = if name == genesis_name {
            has_genesis = true;
            (&genesis_bytes, false)
        } else if name
            .strip_prefix(&genesis_staging)
            .is_some_and(|pid| pid.parse::<u32>().is_ok())
        {
            (&genesis_bytes, true)
        } else if name
            .strip_prefix(".CURRENT.tmp.")
            .is_some_and(|pid| pid.parse::<u32>().is_ok())
        {
            has_staged_current = true;
            (&current_bytes, true)
        } else {
            return Err(FormatError::Corrupt(format!(
                "missing CURRENT in existing database {}",
                dir.display()
            )));
        };
        if !entry.file_type().map_err(io)?.is_file()
            || entry.metadata().map_err(io)?.len() > expected.len() as u64
        {
            return Err(FormatError::Corrupt(format!(
                "invalid initialization file {name}"
            )));
        }
        let bytes = std::fs::read(entry.path()).map_err(io)?;
        if bytes != *expected && !(allow_prefix && expected.starts_with(&bytes)) {
            return Err(FormatError::Corrupt(format!(
                "invalid initialization file {name}"
            )));
        }
    }

    if !has_genesis {
        if has_staged_current {
            return Err(FormatError::Corrupt(
                "initial CURRENT has no genesis manifest".into(),
            ));
        }
        Manifest::publish(&genesis_path, &genesis)?;
    }
    Current::publish(path, &current)?;
    Ok(current)
}

fn lock_directory(dir: &Path, create: bool) -> Result<File, FormatError> {
    if create {
        std::fs::create_dir_all(dir)
            .map_err(|e| FormatError::Io(format!("create {}: {e}", dir.display())))?;
    }
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(create)
        .truncate(false) // the lock file is just a lock handle — never truncate
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| FormatError::Io(format!("open LOCK {}: {e}", path.display())))?;
    // CI observed a Locked on a reopen microseconds after the previous
    // holder's drop (Linux, one run in three) — a hold-over the code
    // cannot produce. Retry a short window on WouldBlock; a live second
    // writer still fails closed (§19), and the OS reason rides the error
    // so a recurrence names its real cause.
    let mut attempt = 0;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if attempt < 10 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => {
                return Err(FormatError::Locked(format!(
                    "database directory is held by another process: {} ({e:?})",
                    dir.display()
                )));
            }
        }
    }
}

/// MRFC-0080 R1 — `rlog/<first seq, zero-padded>.wal`: lexical = seq order.
fn rlog_path(dir: &Path, first_seq: u64) -> PathBuf {
    dir.join(RLOG_DIR).join(format!("{first_seq:020}.wal"))
}

/// The archive files as (first seq, path), oldest first; none when the
/// directory was never created.
fn rlog_files(dir: &Path) -> Result<Vec<(u64, PathBuf)>, FormatError> {
    let rd = match std::fs::read_dir(dir.join(RLOG_DIR)) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(FormatError::Io(format!("read rlog: {e}"))),
    };
    let mut files = Vec::new();
    for entry in rd {
        let path = entry
            .map_err(|e| FormatError::Io(format!("read rlog: {e}")))?
            .path();
        // only published `.wal` files — publish_atomic's staging names differ
        if path.extension().and_then(|x| x.to_str()) != Some("wal") {
            continue;
        }
        if let Some(seq) = path
            .file_stem()
            .and_then(|x| x.to_str())
            .and_then(|x| x.parse().ok())
        {
            files.push((seq, path));
        }
    }
    files.sort();
    Ok(files)
}

// A hint refresh changes only an already-fenced reason. The same lock used
// by fence() excludes a concurrent replacement from losing a newer fence.
impl Db {
    pub fn replace_fence_reason(&self, expected: &str, replacement: String) -> bool {
        // justified: RwLock poison is unrecoverable
        let mut reason = self.fenced.write().unwrap();
        if reason.as_deref() != Some(expected) {
            return false;
        }
        *reason = Some(replacement);
        true
    }
}

#[cfg(test)]
mod l1_router_tests {
    use super::{routed_l1_prefix, SegmentRecord};

    fn record(level: u8, min: &[u8], max: &[u8]) -> SegmentRecord {
        SegmentRecord {
            segment_id: 0,
            level,
            key_min: min.to_vec(),
            key_max: max.to_vec(),
            seq_lo: 0,
            seq_hi: 0,
            record_count: 0,
            file_size: 0,
            checksum: 0,
        }
    }

    #[test]
    fn routing_falls_back_for_overlap_or_interleaved_levels() {
        let a = record(1, b"a", b"c");
        let b = record(1, b"c", b"e");
        let l0 = record(0, b"a", b"z");
        assert_eq!(
            routed_l1_prefix(&[a.clone(), b.clone(), l0.clone()]),
            Some(2)
        );
        assert_eq!(routed_l1_prefix(&[a.clone(), record(1, b"b", b"d")]), None);
        assert_eq!(routed_l1_prefix(&[a, l0, b]), None);
    }
}
