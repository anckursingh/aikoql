//! V2-Adopt — the kernel `StorageEngine` adapter over the v2 Db.
//!
//! PR#2 review SE-05: the adapter holds the Db DIRECTLY (no outer
//! RwLock). The Db owns its synchronization — Sync/Async writes hold the
//! state lock across seq → append → sync → apply (frame order == seq
//! order), GroupCommit mode routes through the committer thread, and reads
//! share via the state read-lock. An adapter-side RwLock would serialize
//! write_batch calls BEFORE they reach the queue and defeat group commit
//! (every group of one). Defaults are the v2 defaults (Sync durability,
//! 64 MiB memtable, 8 MiB block cache) — one Config knob away for a caller
//! that wants others (V2-Adopt gate: memory limits configurable). Writes go
//! through `Db::write` — one frame per batch, durable before the ack,
//! all-or-nothing by construction (M2). An empty batch is a no-op
//! (KSE-005 — `Db::write` rejects empty frames, so the adapter never
//! forwards one). REC-002: snapshot/restore on v2 route through the
//! engine-native path (§58–60) — `snapshot_to` here, `snapshot::restore_from`
//! beside it.

use crate::compaction::CompactStats;
use crate::db::{CheckpointInfo, Config, Db};
use crate::snapshot::{RestoreInfo, SnapshotInfo};
use crate::stats::{DbStats, ReadPathStats};
use crate::wal::{Op, WalFrame};
use aikoql_kernel::knowledge::kom::{KError, KResult};
use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
use std::path::Path;

fn se(e: impl std::fmt::Display) -> KError {
    KError::Store(format!("aikoql-v2: {e}"))
}

/// Design §22 — the OPTIONAL storage admin capability, never shipped: a
/// caller that opened the concrete v2 engine can also inspect and drive
/// it (stats, compaction, checkpoint, snapshot) without breaking the
/// `StorageEngine` contract. Value-opaque surface — nothing here decrypts
/// or reads user values, so an MCP adapter may hold it beside an
/// EncryptedStore wrap.
pub trait StorageAdminApi: Send + Sync {
    fn storage_stats(&self) -> KResult<DbStats>;
    fn storage_compact(&self) -> KResult<CompactStats>;
    fn storage_checkpoint(&self) -> KResult<CheckpointInfo>;
    /// AK-7: physically remove deleted values: flush (the write-ahead log is truncated) and merge every
    /// segment, so a value shadowed by a delete is in no file. `compact()` skips a single segment; this does not.
    fn storage_purge(&self) -> KResult<CompactStats>;
    fn snapshot_to(&self, dir: &Path) -> KResult<SnapshotInfo>;
    fn restore_from(&self, dir: &Path) -> KResult<RestoreInfo>;
    /// MRFC-0080 R3a — the leader side of the replication stream (see
    /// `Db::log_since` / `release_log` / `last_seq`).
    fn log_since(&self, after: u64, max: usize) -> KResult<Vec<WalFrame>>;
    fn release_log(&self, upto: u64) -> KResult<()>;
    fn last_seq(&self) -> u64;
    /// MRFC-0080 R4 — refuse client writes from now on (a later call
    /// replaces the reason).
    fn fence(&self, why: String);
    /// Why client writes are refused right now — None while they are not.
    fn fence_reason(&self) -> Option<String>;
    /// Refresh an existing reason only if no intervening fence replaced it.
    fn replace_fence_reason(&self, _expected: &str, _replacement: String) -> bool {
        false
    }
    /// MRFC-0080 standby reads — apply one leader frame (a read replica
    /// replicates into its open engine).
    fn apply_replicated(&self, seq: u64, ops: &[Op]) -> KResult<u64>;
    /// MRFC-0080 R4b — arm the synchronous-replication wait.
    fn set_commit_gate(&self, gate: crate::db::CommitGate);
}

/// AIKOQL v2 engine: WAL → memtable → immutable segments, served
/// through the kernel's storage contract. NOT the production default —
/// the V2-Adopt gate (KSE-20 conformance + §26 matrix) decides that.
pub struct AikoqlStorageEngineV2 {
    db: Db,
}

impl AikoqlStorageEngineV2 {
    /// Open (or create) a durable database at `path` with the v2 defaults.
    pub fn open(path: impl AsRef<Path>) -> KResult<Self> {
        let db = Db::open(Config::new(path.as_ref().to_path_buf())).map_err(se)?;
        Ok(AikoqlStorageEngineV2 { db })
    }

    /// Open with an explicit Config — the memory-limit knobs (memtable
    /// bytes, block cache bytes) live here (§26: configurable memory).
    pub fn open_with_config(config: Config) -> KResult<Self> {
        let db = Db::open(config).map_err(se)?;
        Ok(AikoqlStorageEngineV2 { db })
    }

    /// MRFC-0080 R2 — the Db under the kernel: a leader serves
    /// `log_since` / `release_log` from it while the kernel writes.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// SE2-M21 — the Db's cumulative read-path counters, reachable through
    /// the adapter: the attribution probe measures the kernel leg (kernel
    /// op → engine gets) against the engine leg (this engine's gets) on
    /// one dataset.
    pub fn read_path_stats(&self) -> KResult<ReadPathStats> {
        Ok(self.db.read_path_stats())
    }

    /// SE-05 regression hook: commit fsyncs so far — the grouping evidence
    /// (fsyncs strictly below batch count proves the adapter no longer
    /// serializes writers before the commit queue).
    pub fn fsync_count(&self) -> u64 {
        self.db.fsync_count()
    }
}

impl StorageAdminApi for AikoqlStorageEngineV2 {
    fn storage_stats(&self) -> KResult<DbStats> {
        Ok(self.db.stats())
    }

    fn storage_compact(&self) -> KResult<CompactStats> {
        self.db.compact().map_err(se)
    }

    fn storage_checkpoint(&self) -> KResult<CheckpointInfo> {
        self.db.checkpoint_now().map_err(se)
    }

    fn storage_purge(&self) -> KResult<CompactStats> {
        self.db.flush().map_err(se)?;
        // shortcut: merges the whole store per purge (measured 0.58 s for 44 MB, release, ~13 ms/MB: about 2 min at 10 GB);
        // merge only the segments that held the erased keys when stores grow large
        let stats = self
            .db
            .compact_with(&crate::compaction::KeepAll)
            .map_err(se)?;
        // a segment a running snapshot pinned outlived the merge: not done until it is gone (the caller retries)
        match self.db.remove_pin_skipped().map_err(se)? {
            0 => Ok(stats),
            n => Err(KError::Retryable(format!(
                "{n} obsolete segment(s) still pinned by a running snapshot"
            ))),
        }
    }

    fn snapshot_to(&self, dir: &Path) -> KResult<SnapshotInfo> {
        self.db.snapshot_to(dir).map_err(se)
    }

    fn log_since(&self, after: u64, max: usize) -> KResult<Vec<WalFrame>> {
        self.db.log_since(after, max).map_err(se)
    }

    fn release_log(&self, upto: u64) -> KResult<()> {
        self.db.release_log(upto).map_err(se)
    }

    fn last_seq(&self) -> u64 {
        self.db.last_seq()
    }

    fn fence(&self, why: String) {
        self.db.fence(why)
    }

    fn fence_reason(&self) -> Option<String> {
        self.db.fence_reason()
    }

    fn replace_fence_reason(&self, expected: &str, replacement: String) -> bool {
        self.db.replace_fence_reason(expected, replacement)
    }

    fn apply_replicated(&self, seq: u64, ops: &[Op]) -> KResult<u64> {
        self.db.apply_replicated(seq, ops).map_err(se)
    }

    fn set_commit_gate(&self, gate: crate::db::CommitGate) {
        self.db.set_commit_gate(gate)
    }

    fn restore_from(&self, dir: &Path) -> KResult<RestoreInfo> {
        self.db.restore_from_dir(dir).map_err(se)
    }
}

impl StorageEngine for AikoqlStorageEngineV2 {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.db.get(key).map_err(se)
    }

    fn get_many(&self, keys: &[&[u8]]) -> KResult<Vec<Option<Vec<u8>>>> {
        self.db.get_many(keys).map_err(se)
    }

    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.db.scan(prefix).map_err(se)
    }

    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.db.scan_from(prefix, start).map_err(se)
    }

    fn scan_limit(&self, prefix: &[u8], limit: usize) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.db.scan_from_limit(prefix, prefix, limit).map_err(se)
    }

    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.db.predecessor(prefix, at).map_err(se)
    }

    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.db.scan_page(prefix, after, limit).map_err(se)
    }

    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        if batch.is_empty() {
            return Ok(()); // KSE-005: no state change
        }
        // Puts before dels — the shared contract order (KSE-006).
        let mut ops = Vec::with_capacity(batch.puts.len() + batch.dels.len());
        for (k, v) in &batch.puts {
            ops.push(Op::Put(k.clone(), v.clone()));
        }
        for k in &batch.dels {
            ops.push(Op::Delete(k.clone()));
        }
        self.db.write(&ops).map_err(se)?;
        Ok(())
    }
}

#[cfg(test)]
mod purge_tests {
    use super::*;
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};

    fn holding(dir: &Path, needle: &[u8]) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                std::fs::read(e.path()).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            })
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_segment_a_snapshot_pinned_during_the_purge_is_removed_once_the_pin_is_gone() {
        const CANARY: &[u8] = b"CANARY-pinned-segment";
        let d = std::env::temp_dir().join(format!("aikoql-v2-purge-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = AikoqlStorageEngineV2::open(&d).unwrap();
        let put = |k: &[u8], v: &[u8]| {
            let mut b = WriteBatch::new();
            b.put(k.to_vec(), v.to_vec());
            e.write_batch(&b).unwrap();
        };
        put(b"a", CANARY);
        e.db().flush().unwrap();
        put(b"b", b"other");
        e.db().flush().unwrap();
        let mut b = WriteBatch::new();
        b.del(b"a".to_vec());
        e.write_batch(&b).unwrap();
        let seg = holding(&d, CANARY)
            .into_iter()
            .find(|n| n.ends_with(".seg"))
            .expect("a table file holds the canary");
        e.db()
            .state
            .write()
            .unwrap()
            .snapshot_pins
            .insert(seg.clone());
        let pinned = e.storage_purge();
        assert!(
            pinned.is_err(),
            "a purge that could not remove a pinned file reported done: {pinned:?}"
        );
        assert!(
            d.join(&seg).exists(),
            "a file a running snapshot still pins was deleted"
        );
        e.db().state.write().unwrap().snapshot_pins.remove(&seg);
        e.storage_purge().unwrap();
        assert!(
            holding(&d, CANARY).is_empty(),
            "the pinned file was never removed: {:?}",
            holding(&d, CANARY)
        );
        assert_eq!(e.get(b"b").unwrap().as_deref(), Some(&b"other"[..]));
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_pinned_leftover_lost_by_a_restart_is_removed_when_the_store_opens() {
        const CANARY: &[u8] = b"CANARY-restart-leftover";
        let d = std::env::temp_dir().join(format!("aikoql-v2-purge-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        {
            let e = AikoqlStorageEngineV2::open(&d).unwrap();
            let mut b = WriteBatch::new();
            b.put(b"a".to_vec(), CANARY.to_vec());
            e.write_batch(&b).unwrap();
            e.db().flush().unwrap();
            let mut b = WriteBatch::new();
            b.put(b"b".to_vec(), b"other".to_vec());
            e.write_batch(&b).unwrap();
            e.db().flush().unwrap();
            let mut b = WriteBatch::new();
            b.del(b"a".to_vec());
            e.write_batch(&b).unwrap();
            let seg = holding(&d, CANARY)
                .into_iter()
                .find(|n| n.ends_with(".seg"))
                .unwrap();
            e.db().state.write().unwrap().snapshot_pins.insert(seg);
            assert!(e.storage_purge().is_err());
        } // a restart while the leftover is still pinned: its in-memory record is gone
        let e = AikoqlStorageEngineV2::open(&d).unwrap();
        assert!(
            holding(&d, CANARY).is_empty(),
            "the leftover outlived the restart: {:?}",
            holding(&d, CANARY)
        );
        assert_eq!(e.get(b"b").unwrap().as_deref(), Some(&b"other"[..]));
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod predecessor_tests {
    use super::*;

    #[test]
    fn predecessor_matches_visible_rows_across_flushes_and_tombstones() {
        let dir = std::env::temp_dir().join(format!(
            "aikoql-v2-predecessor-parity-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = AikoqlStorageEngineV2::open(&dir).unwrap();
        let mut first = WriteBatch::new();
        for i in 0..50u8 {
            first.put(vec![b'h', b'/', i], vec![i]);
        }
        first.put(b"i/foreign".to_vec(), b"other".to_vec());
        store.write_batch(&first).unwrap();
        store.db().flush().unwrap();
        let mut second = WriteBatch::new();
        second.del(vec![b'h', b'/', 20]);
        second.put(vec![b'h', b'/', 30], b"new".to_vec());
        second.put(vec![b'h', b'/', 51], b"last".to_vec());
        store.write_batch(&second).unwrap();
        store.db().flush().unwrap();
        let visible = store.scan(b"h/").unwrap();
        for at in (0..=60u8).map(|i| vec![b'h', b'/', i]) {
            let expected = visible.iter().rev().find(|(key, _)| key <= &at).cloned();
            assert_eq!(
                store.predecessor(b"h/", &at).unwrap(),
                expected,
                "at {at:?}"
            );
        }
        assert_eq!(store.predecessor(b"h/", b"g/").unwrap(), None);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn predecessor_seeks_one_end_block_instead_of_decoding_history() {
        let dir = std::env::temp_dir().join(format!(
            "aikoql-v2-predecessor-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = AikoqlStorageEngineV2::open(&dir).unwrap();
        let mut batch = WriteBatch::new();
        for i in 0..4096u32 {
            batch.put(format!("gdec/target/{i:08}").into_bytes(), vec![7; 256]);
        }
        store.write_batch(&batch).unwrap();
        store.db().flush().unwrap();
        let before = store.read_path_stats().unwrap().entries_decoded;
        let row = store
            .predecessor(b"gdec/target/", b"gdec/target/99999999")
            .unwrap()
            .unwrap();
        let decoded = store.read_path_stats().unwrap().entries_decoded - before;
        assert_eq!(row.0, b"gdec/target/00004095");
        assert!(decoded < 512, "predecessor decoded {decoded} history rows");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
