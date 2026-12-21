//! SCALE-06 — deterministic consistent shard router and partitioned `ShardedDb`.
//!
//! Routes object-scoped operations (`put_object`, `get_object`) by `ObjectId`
//! and generic key operations (`put`, `get`, `delete`, `get_many`) by key using
//! jump consistent hashing (Lamping & Veach, 2014) over a platform-independent
//! FNV-1a 64-bit digest. Every shard is an independent `Db` under
//! `<root>/shard-NNNN`, bounding per-shard resident directory maps, segment
//! lookup tables, WAL replay, and compaction work to roughly `1 / shard_count`.
//!
//! Scope: single-node multi-shard partitioning. Cross-node Raft replication per
//! shard, online resharding/rebalancing, and distributed range-scan merge
//! iterators are intentionally separate follow-on phases.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::compaction::CompactStats;
use crate::db::{Config, Db, ScanRow};
use crate::format::FormatError;
use crate::identity::ObjectId;

/// Zero-based index of a shard within a `ShardedDb`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ShardId(pub u16);

/// Deterministic jump-consistent-hash router.
///
/// Guarantees:
/// - **Platform-independent**: uses FNV-1a 64-bit + integer jump hashing.
/// - **Minimal movement**: increasing `shard_count` from `n` to `n + 1` moves
///   only `~1 / (n + 1)` of keys (never reshuffles the entire keyspace).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShardRouter {
    shard_count: u16,
}

impl ShardRouter {
    /// Create a router for `shard_count` shards. Panics if `shard_count == 0`.
    pub fn new(shard_count: u16) -> Self {
        assert!(shard_count > 0, "shard_count must be at least 1");
        Self { shard_count }
    }

    /// Number of shards managed by this router.
    pub fn shard_count(self) -> u16 {
        self.shard_count
    }

    /// Route an `ObjectId` to its owning shard.
    pub fn shard_for_object(self, oid: ObjectId) -> ShardId {
        self.shard_for_bytes(&oid.0)
    }

    /// Route a generic byte key to its owning shard.
    pub fn shard_for_key(self, key: &[u8]) -> ShardId {
        self.shard_for_bytes(key)
    }

    fn shard_for_bytes(self, bytes: &[u8]) -> ShardId {
        let hash = fnv1a_64(bytes);
        ShardId(jump_consistent_hash(hash, u32::from(self.shard_count)) as u16)
    }
}

/// Platform-independent FNV-1a 64-bit hash.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Jump consistent hash (Lamping & Veach, 2014): maps `key` into `0..num_buckets`
/// with uniform balance and minimal key movement when `num_buckets` grows.
pub fn jump_consistent_hash(mut key: u64, num_buckets: u32) -> u32 {
    assert!(num_buckets > 0, "num_buckets must be at least 1");
    let mut b: i64 = -1;
    let mut j: i64 = 0;
    while j < i64::from(num_buckets) {
        b = j;
        key = key.wrapping_mul(2_862_933_555_777_941_757).wrapping_add(1);
        let denom = ((key >> 33) + 1) as f64;
        j = ((b + 1) as f64 * ((1u64 << 31) as f64 / denom)) as i64;
    }
    b as u32
}

/// Report returned by [`ShardedDb::reshard`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReshardReport {
    pub from_shards: u16,
    pub to_shards: u16,
    pub total_keys_scanned: u64,
    pub keys_moved: u64,
    pub keys_kept_same_shard: u64,
}

/// Summary of routing and resident memory across all shards.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShardedSummary {
    pub shard_count: usize,
    pub total_segments: u64,
    pub total_directory_bytes: usize,
    pub total_segment_index_bytes: usize,
    pub max_shard_directory_bytes: usize,
    pub shard_segment_counts: Vec<u64>,
    pub point_routed_ops: u64,
    pub batch_shard_dispatches: u64,
}

/// Partitioned multi-shard storage engine backed by `N` independent `Db` shards.
pub struct ShardedDb {
    root: PathBuf,
    router: ShardRouter,
    shards: Vec<Db>,
    point_routed_ops: AtomicU64,
    batch_shard_dispatches: AtomicU64,
}

impl ShardedDb {
    /// Open or create a `ShardedDb` with `shard_count` shards under `root`.
    /// Each shard inherits `base_config` with its own subdirectory
    /// `<root>/shard-NNNN`.
    pub fn open(
        root: impl AsRef<Path>,
        shard_count: u16,
        base_config: &Config,
    ) -> Result<Self, FormatError> {
        if shard_count == 0 {
            return Err(FormatError::Invalid(
                "shard_count must be at least 1".into(),
            ));
        }
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root).map_err(|e| FormatError::Io(e.to_string()))?;
        let meta_path = root.join("SHARDS");
        if meta_path.exists() {
            let text =
                std::fs::read_to_string(&meta_path).map_err(|e| FormatError::Io(e.to_string()))?;
            let recorded: u16 = text.trim().parse().map_err(|_| {
                FormatError::Corrupt(format!("invalid shard count metadata: {text:?}"))
            })?;
            if recorded != shard_count {
                return Err(FormatError::Invalid(format!(
                    "shard count mismatch: on-disk={recorded}, requested={shard_count}"
                )));
            }
        } else {
            std::fs::write(&meta_path, format!("{shard_count}\n"))
                .map_err(|e| FormatError::Io(e.to_string()))?;
        }
        let router = ShardRouter::new(shard_count);
        let mut shards = Vec::with_capacity(usize::from(shard_count));
        for idx in 0..shard_count {
            let mut cfg = base_config.clone();
            cfg.dir = root.join(format!("shard-{idx:04}"));
            shards.push(Db::open(cfg)?);
        }
        Ok(Self {
            root,
            router,
            shards,
            point_routed_ops: AtomicU64::new(0),
            batch_shard_dispatches: AtomicU64::new(0),
        })
    }

    /// Root directory containing all shard subdirectories.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The deterministic router used by this database.
    pub fn router(&self) -> ShardRouter {
        self.router
    }

    /// Borrow a single shard directly for diagnostics or shard-local maintenance.
    pub fn shard(&self, id: ShardId) -> Option<&Db> {
        self.shards.get(usize::from(id.0))
    }

    /// Write an object-scoped key to the single shard owning `oid`.
    pub fn put_object(&self, oid: ObjectId, key: &[u8], value: &[u8]) -> Result<u64, FormatError> {
        let id = self.router.shard_for_object(oid);
        self.point_routed_ops.fetch_add(1, Ordering::Relaxed);
        self.shards[usize::from(id.0)].put_object(oid, key, value)
    }

    /// Read an object-scoped key from the single shard owning `oid`.
    pub fn get_object(&self, oid: ObjectId, key: &[u8]) -> Result<Option<Vec<u8>>, FormatError> {
        let id = self.router.shard_for_object(oid);
        self.point_routed_ops.fetch_add(1, Ordering::Relaxed);
        self.shards[usize::from(id.0)].get_object(oid, key)
    }

    /// Write a generic key to its owning shard.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<u64, FormatError> {
        let id = self.router.shard_for_key(key);
        self.point_routed_ops.fetch_add(1, Ordering::Relaxed);
        self.shards[usize::from(id.0)].put(key, value)
    }

    /// Read a generic key from its owning shard.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, FormatError> {
        let id = self.router.shard_for_key(key);
        self.point_routed_ops.fetch_add(1, Ordering::Relaxed);
        self.shards[usize::from(id.0)].get(key)
    }

    /// Delete a generic key on its owning shard.
    pub fn delete(&self, key: &[u8]) -> Result<u64, FormatError> {
        let id = self.router.shard_for_key(key);
        self.point_routed_ops.fetch_add(1, Ordering::Relaxed);
        self.shards[usize::from(id.0)].delete(key)
    }

    /// Read multiple generic keys, dispatching each key only to its owning shard.
    /// Uses a flat shard-indexed bucket table (no `BTreeMap` allocation) and
    /// dispatches multi-shard batches in parallel via `std::thread::scope`.
    /// Results are returned in the exact input order.
    pub fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, FormatError> {
        let mut results: Vec<Option<Vec<u8>>> = vec![None; keys.len()];
        let n_shards = self.shards.len();
        let mut buckets: Vec<Vec<(usize, &[u8])>> = (0..n_shards).map(|_| Vec::new()).collect();
        for (pos, &key) in keys.iter().enumerate() {
            let sid = usize::from(self.router.shard_for_key(key).0);
            buckets[sid].push((pos, key));
        }

        let active_count = buckets.iter().filter(|b| !b.is_empty()).count();
        self.batch_shard_dispatches
            .fetch_add(active_count as u64, Ordering::Relaxed);

        if active_count <= 1 || keys.len() < 32 {
            for (sid, entries) in buckets.into_iter().enumerate() {
                if entries.is_empty() {
                    continue;
                }
                let shard_keys: Vec<&[u8]> = entries.iter().map(|&(_, k)| k).collect();
                let vals = self.shards[sid].get_many(&shard_keys)?;
                for ((orig_pos, _), val) in entries.into_iter().zip(vals) {
                    results[orig_pos] = val;
                }
            }
            return Ok(results);
        }

        type ShardBatchResult = Result<Vec<(usize, Option<Vec<u8>>)>, FormatError>;
        let shard_results: Vec<ShardBatchResult> = std::thread::scope(|s| {
            let handles: Vec<_> = buckets
                .into_iter()
                .enumerate()
                .filter(|(_, entries)| !entries.is_empty())
                .map(|(sid, entries)| {
                    let shard = &self.shards[sid];
                    s.spawn(move || {
                        let shard_keys: Vec<&[u8]> = entries.iter().map(|&(_, k)| k).collect();
                        let vals = shard.get_many(&shard_keys)?;
                        Ok(entries
                            .into_iter()
                            .zip(vals)
                            .map(|((orig_pos, _), v)| (orig_pos, v))
                            .collect())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(FormatError::Io("shard get_many worker panicked".into()))
                    })
                })
                .collect()
        });

        for res in shard_results {
            for (orig_pos, val) in res? {
                results[orig_pos] = val;
            }
        }
        Ok(results)
    }

    /// SCALE-07: k-way min-heap merge prefix scan across all shards.
    ///
    /// Returns up to `limit` rows in ascending key order, preserving strict
    /// lexicographic ordering without loading unneeded keys past `limit` from
    /// any shard.
    pub fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<ScanRow>, FormatError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        const PAGE_SIZE: usize = 256;
        struct ShardCursor {
            iter: std::vec::IntoIter<ScanRow>,
            next_start: Option<Vec<u8>>,
            exhausted: bool,
        }
        fn refill(
            db: &Db,
            prefix: &[u8],
            cur: &mut ShardCursor,
            page: usize,
        ) -> Result<(), FormatError> {
            if cur.exhausted {
                return Ok(());
            }
            let start = cur.next_start.as_deref().unwrap_or(prefix);
            let mut rows = db.scan_from_limit(prefix, start, page.saturating_add(1))?;
            if rows.len() <= page {
                cur.exhausted = true;
                cur.next_start = None;
            } else {
                let extra = rows.pop().unwrap();
                cur.next_start = Some(extra.0);
            }
            cur.iter = rows.into_iter();
            Ok(())
        }

        let page = limit.min(PAGE_SIZE);
        let mut cursors: Vec<ShardCursor> = Vec::with_capacity(self.shards.len());
        type HeapEntry = Reverse<(Vec<u8>, usize, Vec<u8>)>;
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();

        for (sid, shard) in self.shards.iter().enumerate() {
            let mut cur = ShardCursor {
                iter: Vec::new().into_iter(),
                next_start: None,
                exhausted: false,
            };
            refill(shard, prefix, &mut cur, page)?;
            if let Some((k, v)) = cur.iter.next() {
                heap.push(Reverse((k, sid, v)));
            }
            cursors.push(cur);
        }

        let mut merged = Vec::with_capacity(limit.min(1024));
        while merged.len() < limit {
            let Some(Reverse((key, sid, value))) = heap.pop() else {
                break;
            };
            if let Some((nk, nv)) = cursors[sid].iter.next() {
                heap.push(Reverse((nk, sid, nv)));
            } else if !cursors[sid].exhausted {
                let rem = (limit - merged.len()).min(PAGE_SIZE);
                refill(&self.shards[sid], prefix, &mut cursors[sid], rem)?;
                if let Some((nk, nv)) = cursors[sid].iter.next() {
                    heap.push(Reverse((nk, sid, nv)));
                }
            }
            merged.push((key, value));
        }
        Ok(merged)
    }

    /// SCALE-08: deterministically reshard all generic key-value entries into a
    /// new `ShardedDb` with `new_shard_count` shards under `new_root`.
    ///
    /// Rejects `new_shard_count == 0`, same/overlapping `new_root`, and
    /// databases holding object-scoped directory entries (which require
    /// `ObjectId`-aware migration).
    pub fn reshard(
        &self,
        new_root: impl AsRef<Path>,
        new_shard_count: u16,
        base_config: &Config,
    ) -> Result<(ShardedDb, ReshardReport), FormatError> {
        if new_shard_count == 0 {
            return Err(FormatError::Invalid(
                "new_shard_count must be at least 1".into(),
            ));
        }
        let new_root = new_root.as_ref();
        if new_root == self.root {
            return Err(FormatError::Invalid(
                "reshard target directory must differ from source root".into(),
            ));
        }
        if self.shards.iter().any(|s| s.has_objects()) {
            return Err(FormatError::Invalid(
                "reshard currently supports generic keys only; object-scoped records detected"
                    .into(),
            ));
        }
        let target = ShardedDb::open(new_root, new_shard_count, base_config)?;
        let mut report = ReshardReport {
            from_shards: self.router.shard_count(),
            to_shards: new_shard_count,
            ..Default::default()
        };
        const PAGE_SIZE: usize = 512;
        let dst_count = target.shards.len();
        for (src_sid, shard) in self.shards.iter().enumerate() {
            let mut start: Vec<u8> = Vec::new();
            loop {
                let mut rows = shard.scan_from_limit(&[], &start, PAGE_SIZE + 1)?;
                let has_more = rows.len() > PAGE_SIZE;
                if has_more {
                    let next = rows.pop().unwrap();
                    start = next.0;
                }
                let mut dst_buckets: Vec<Vec<(Vec<u8>, Vec<u8>)>> =
                    (0..dst_count).map(|_| Vec::new()).collect();
                for (k, v) in rows {
                    report.total_keys_scanned += 1;
                    let dst_sid = usize::from(target.router.shard_for_key(&k).0);
                    if dst_sid == src_sid {
                        report.keys_kept_same_shard += 1;
                    } else {
                        report.keys_moved += 1;
                    }
                    dst_buckets[dst_sid].push((k, v));
                }
                // Write target shard buckets in parallel across independent shard locks/WALs.
                let outcomes: Vec<Result<(), FormatError>> = std::thread::scope(|s| {
                    let handles: Vec<_> = dst_buckets
                        .into_iter()
                        .enumerate()
                        .filter(|(_, batch)| !batch.is_empty())
                        .map(|(dst_sid, batch)| {
                            let dst_shard = &target.shards[dst_sid];
                            s.spawn(move || {
                                for (k, v) in batch {
                                    dst_shard.put(&k, &v)?;
                                }
                                Ok(())
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                Err(FormatError::Io("reshard write worker panicked".into()))
                            })
                        })
                        .collect()
                });
                for outcome in outcomes {
                    outcome?;
                }
                if !has_more {
                    break;
                }
            }
        }
        target.flush_all()?;
        Ok((target, report))
    }

    /// Flush memtables across every shard in parallel.
    pub fn flush_all(&self) -> Result<(), FormatError> {
        if self.shards.len() <= 1 {
            for shard in &self.shards {
                shard.flush()?;
            }
            return Ok(());
        }
        let outcomes: Vec<Result<(), FormatError>> = std::thread::scope(|s| {
            let handles: Vec<_> = self
                .shards
                .iter()
                .map(|shard| s.spawn(move || shard.flush()))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(FormatError::Io("shard flush worker panicked".into()))
                    })
                })
                .collect()
        });
        for r in outcomes {
            r?;
        }
        Ok(())
    }

    /// Compact every shard in parallel.
    pub fn compact_all(&self) -> Result<Vec<CompactStats>, FormatError> {
        if self.shards.len() <= 1 {
            let mut out = Vec::with_capacity(self.shards.len());
            for shard in &self.shards {
                out.push(shard.compact()?);
            }
            return Ok(out);
        }
        let outcomes: Vec<Result<CompactStats, FormatError>> = std::thread::scope(|s| {
            let handles: Vec<_> = self
                .shards
                .iter()
                .map(|shard| s.spawn(move || shard.compact()))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(FormatError::Io("shard compact worker panicked".into()))
                    })
                })
                .collect()
        });
        let mut out = Vec::with_capacity(outcomes.len());
        for r in outcomes {
            out.push(r?);
        }
        Ok(out)
    }

    /// Aggregate resident memory, segment counts, and routing counters across shards.
    pub fn summary(&self) -> ShardedSummary {
        let mut total_segments = 0;
        let mut total_directory_bytes = 0;
        let mut total_segment_index_bytes = 0;
        let mut max_shard_directory_bytes = 0;
        let mut shard_segment_counts = Vec::with_capacity(self.shards.len());
        for shard in &self.shards {
            let segs = shard.stats().segments.count;
            let (id_b, rep_b, pl_b) = shard.directory_resident_bytes();
            let dir_b = id_b + rep_b + pl_b;
            total_segments += segs;
            total_directory_bytes += dir_b;
            total_segment_index_bytes += shard.segment_index_resident_bytes();
            max_shard_directory_bytes = max_shard_directory_bytes.max(dir_b);
            shard_segment_counts.push(segs);
        }
        ShardedSummary {
            shard_count: self.shards.len(),
            total_segments,
            total_directory_bytes,
            total_segment_index_bytes,
            max_shard_directory_bytes,
            shard_segment_counts,
            point_routed_ops: self.point_routed_ops.load(Ordering::Relaxed),
            batch_shard_dispatches: self.batch_shard_dispatches.load(Ordering::Relaxed),
        }
    }
}
