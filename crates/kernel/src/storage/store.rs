//! Storage Engine abstraction (review §4.2: build-vs-use decision).
//!
//! The kernel depends on this trait ONLY — never on a concrete engine.
//! Increment 1 shipped `MemoryEngine` (deterministic, drives the conformance
//! suite); the durable engine is aikoql-storage-v2 (launch S-02).
//!
//! Contract:
//! - `write_batch` MUST be atomic (all-or-nothing) — the commit pipeline's
//!   KO-version + Knowledge-Event + journal-head commit depends on it (MRFC-0008).
//! - `scan` MUST return entries sorted by key, restricted to `prefix`.
//! - Engines MUST be `Send + Sync` and safe for concurrent readers.

use crate::knowledge::kom::{KError, KResult};
use std::collections::BTreeMap;
use std::sync::RwLock;

/// Reserved raw key families for generation-scoped temporal postings.
pub const P_MEM_TIME: &[u8] = b"mt/";
pub const P_MEM_ENTITY: &[u8] = b"mte/";
pub const P_MEM_POSTING_REV: &[u8] = b"mp/";
pub const TEMPORAL_POSTING_PREFIXES: [&[u8]; 3] = [P_MEM_TIME, P_MEM_ENTITY, P_MEM_POSTING_REV];

/// An atomic unit of work against the engine.
#[derive(Default, Debug)]
pub struct WriteBatch {
    pub puts: Vec<(Vec<u8>, Vec<u8>)>,
    pub dels: Vec<Vec<u8>>,
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn put(&mut self, key: Vec<u8>, val: Vec<u8>) {
        self.puts.push((key, val));
    }
    pub fn del(&mut self, key: Vec<u8>) {
        self.dels.push(key);
    }
    pub fn is_empty(&self) -> bool {
        self.puts.is_empty() && self.dels.is_empty()
    }
}

/// Backend-native constraint support (MRFC-0060 Phase C7).
///
/// A backend declares `true` ONLY for constraints it enforces natively with
/// semantics equivalent to the kernel evaluator; the kernel then skips its
/// in-process check for that class. All-false (the default) = kernel
/// enforcement — current behavior of every backend.
///
/// `check` covers domain + check constraints. `unique` covers uniqueness.
/// `not_null` covers required + nullable property checks.
/// `foreign_key` is omitted — no FK constraint exists in the KOM today.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConstraintCapabilities {
    pub unique: bool,
    pub check: bool,
    pub not_null: bool,
}

pub trait StorageEngine: Send + Sync {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>>;
    /// Point lookups for a batch of keys, answers parallel to the input.
    ///
    /// Default loops `get` — one lock/fetch per key. Engines whose per-call
    /// overhead dominates (state locks, block fetches) override with a
    /// batched implementation. Encrypting wrappers inherit the default and
    /// route through their own transformed `get`.
    fn get_many(&self, keys: &[&[u8]]) -> KResult<Vec<Option<Vec<u8>>>> {
        keys.iter().map(|k| self.get(k)).collect()
    }
    /// Prefix scan, sorted ascending by key.
    ///
    /// Implementations MUST seek directly to the prefix range rather than
    /// iterating from the beginning of the key space. Backends that cannot
    /// support this (e.g. external
    /// stores without native prefix iteration) must document the limitation.
    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>>;
    /// Prefix scan that stops after at most `limit` live entries. Hosts that
    /// require bounded scanning must not silently fall back to a full scan.
    fn scan_limit(&self, _prefix: &[u8], _limit: usize) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Err(KError::UnsupportedOperation("bounded prefix scan".into()))
    }
    /// P4-M4 — bounded forward seek: ascending entries with the given
    /// prefix whose keys are at or after `start`.
    ///
    /// Default filters a full scan (correct, unbounded); engines with real
    /// range iterators override with a direct seek. Same MUST-seek contract
    /// as `scan`.
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self
            .scan(prefix)?
            .into_iter()
            .filter(|(k, _)| k.as_slice() >= start)
            .collect())
    }
    /// P4-M4 — bounded predecessor lookup: the single row with the given
    /// prefix whose key is the largest key at or before `at` (the
    /// predecessor of `at` when `at` itself is absent). `at` must extend
    /// the prefix (every caller passes a key inside the prefix range);
    /// None when no prefix-matching row exists at or before `at`.
    ///
    /// Default filters a full scan (correct, O(prefix-range)); engines with
    /// reverse-capable range iterators override with a direct seek that
    /// touches exactly one row.
    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(self
            .scan(prefix)?
            .into_iter()
            .rfind(|(k, _)| k.as_slice() <= at))
    }
    /// One page of a prefix: at most `limit` ascending entries with the
    /// given prefix whose keys sort strictly after `after` (from the start
    /// of the prefix when none). An empty page ends the prefix.
    ///
    /// Default filters `scan_from` and is kept for test doubles only: every
    /// engine the server runs on overrides it so that rows past the page are
    /// never read.
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let start = after.map_or_else(|| prefix.to_vec(), successor);
        Ok(self
            .scan_from(prefix, &start)?
            .into_iter()
            .take(limit)
            .collect())
    }
    /// Atomically apply the batch (all-or-nothing).
    fn write_batch(&self, batch: &WriteBatch) -> KResult<()>;
    /// Native constraint support declared by this backend.
    /// Default: none — kernel enforces all constraints in-process.
    fn constraint_capabilities(&self) -> ConstraintCapabilities {
        ConstraintCapabilities::default()
    }
}

/// The smallest key sorting after `key`: a seek to it starts strictly after `key`.
pub fn successor(key: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(key.len() + 1);
    v.extend_from_slice(key);
    v.push(0);
    v
}

/// In-memory engine: deterministic, fast, and the reference implementation
/// for the conformance suite. NOT durable — see milestone doc for the
/// durability roadmap.
pub struct MemoryEngine {
    map: RwLock<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl MemoryEngine {
    pub fn new() -> Self {
        MemoryEngine {
            map: RwLock::new(BTreeMap::new()),
        }
    }

    /// Test/debug helper: number of live keys.
    pub fn len(&self) -> usize {
        self.map.read().map(|m| m.len()).unwrap_or(0)
    }
}

impl Default for MemoryEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn poisoned() -> KError {
    KError::Store("engine lock poisoned".into())
}

impl StorageEngine for MemoryEngine {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        let m = self.map.read().map_err(|_| poisoned())?;
        Ok(m.get(key).cloned())
    }

    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scan_limit(prefix, usize::MAX)
    }

    fn scan_limit(&self, prefix: &[u8], limit: usize) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let m = self.map.read().map_err(|_| poisoned())?;
        Ok(m.range(prefix.to_vec()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .take(limit)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }

    /// AG-21 — a seek: the range starts at `start` (clamped into the prefix)
    /// instead of filtering the whole prefix.
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let m = self.map.read().map_err(|_| poisoned())?;
        Ok(m.range(start.max(prefix).to_vec()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }

    /// P4-M4 — in-range prefix rows sort above non-prefix rows, so one
    /// next_back step finds the predecessor or proves absence (O(log n)).
    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        if at < prefix {
            return Ok(None); // std BTreeMap panics on inverted range bounds
        }
        let m = self.map.read().map_err(|_| poisoned())?;
        Ok(m.range(prefix.to_vec()..=at.to_vec())
            .next_back()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone())))
    }

    /// A seek past `after`, then at most `limit` rows: the map is never walked further.
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let start = after.map_or_else(|| prefix.to_vec(), successor);
        let m = self.map.read().map_err(|_| poisoned())?;
        Ok(m.range(start.as_slice().max(prefix).to_vec()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .take(limit)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }

    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        // Single write lock => atomic application; no failure modes mid-apply.
        let mut m = self.map.write().map_err(|_| poisoned())?;
        for (k, v) in &batch.puts {
            m.insert(k.clone(), v.clone());
        }
        for k in &batch.dels {
            m.remove(k);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn batch_is_atomic_and_ordered() {
        let e = MemoryEngine::new();
        let mut b = WriteBatch::new();
        b.put(b"a/1".to_vec(), vec![1]);
        b.put(b"a/2".to_vec(), vec![2]);
        b.put(b"b/1".to_vec(), vec![3]);
        e.write_batch(&b).unwrap();
        assert_eq!(e.len(), 3);

        let mut b2 = WriteBatch::new();
        b2.del(b"a/1".to_vec());
        b2.put(b"a/3".to_vec(), vec![9]);
        e.write_batch(&b2).unwrap();

        assert_eq!(e.get(b"a/1").unwrap(), None);
        assert_eq!(e.get(b"a/2").unwrap(), Some(vec![2]));
        assert_eq!(e.get(b"a/3").unwrap(), Some(vec![9]));
    }

    #[test]
    fn scan_is_prefix_limited_and_sorted() {
        let e = MemoryEngine::new();
        let mut b = WriteBatch::new();
        for k in [&b"p/c"[..], &b"p/a"[..], &b"p/b"[..], &b"q/a"[..]] {
            b.put(k.to_vec(), vec![0]);
        }
        e.write_batch(&b).unwrap();
        let got: Vec<Vec<u8>> = e.scan(b"p/").unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(got, vec![b"p/a".to_vec(), b"p/b".to_vec(), b"p/c".to_vec()]);
    }

    #[test]
    fn get_missing_returns_none() {
        let e = MemoryEngine::new();
        assert_eq!(e.get(b"nope").unwrap(), None);
    }

    #[test]
    fn predecessor_boundary_cases() {
        let e = MemoryEngine::new();
        let mut b = WriteBatch::new();
        for (k, v) in [
            (b"obj/AA".as_slice(), 1u8), // other koids bound the range on both sides
            (b"obj/CC\x00\x00\x00\x00\x00\x00\x00\x01".as_slice(), 2u8),
            (b"obj/BB\x00\x00\x00\x00\x00\x00\x00\x01".as_slice(), 10),
            (b"obj/BB\x00\x00\x00\x00\x00\x00\x00\x05".as_slice(), 30),
            (b"obj/BB\x00\x00\x00\x00\x00\x00\x00\x09".as_slice(), 50),
        ] {
            b.put(k.to_vec(), vec![v]);
        }
        e.write_batch(&b).unwrap();
        let prefix = b"obj/BB";
        let at = b"obj/BB\x00\x00\x00\x00\x00\x00\x00\x07";
        assert_eq!(e.predecessor(prefix, at).unwrap().unwrap().1, vec![30]);
        assert_eq!(
            e.predecessor(prefix, b"obj/BB\x00\x00\x00\x00\x00\x00\x00\x05")
                .unwrap()
                .unwrap()
                .1,
            vec![30]
        );
        assert_eq!(
            e.predecessor(prefix, b"obj/BB\x00\x00\x00\x00\x00\x00\x00\x00")
                .unwrap(),
            None
        );
        assert_eq!(e.predecessor(prefix, b"obj/BA").unwrap(), None);
    }

    /// Every page of `prefix` read `limit` at a time, checking each page: no longer than the
    /// limit, strictly after the cursor, and full unless the next page is empty.
    pub(crate) fn page_all(e: &dyn StorageEngine, prefix: &[u8], limit: usize) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut short = false;
        loop {
            let page = e
                .scan_page(prefix, out.last().map(|k| k.as_slice()), limit)
                .unwrap();
            if page.is_empty() {
                return out;
            }
            assert!(!short, "a short page that was not the last");
            assert!(
                page.len() <= limit,
                "{} rows on a page of {limit}",
                page.len()
            );
            short = page.len() < limit;
            if let Some(last) = out.last() {
                assert!(page[0].0 > *last, "the cursor is exclusive");
            }
            out.extend(page.into_iter().map(|(k, _)| k));
        }
    }

    #[test]
    fn memory_scan_page_walks_the_same_sequence_as_the_scan() {
        let e = MemoryEngine::new();
        let mut b = WriteBatch::new();
        for i in 0..50u8 {
            b.put(vec![b'p', b'/', i], vec![i]);
        }
        b.put(b"o/x".to_vec(), vec![0]);
        b.put(b"q/x".to_vec(), vec![0]);
        e.write_batch(&b).unwrap();
        let want: Vec<Vec<u8>> = e.scan(b"p/").unwrap().into_iter().map(|(k, _)| k).collect();
        for limit in [1, 3, 7, 49, 50, 51, 1000] {
            assert_eq!(page_all(&e, b"p/", limit), want, "limit {limit}");
        }
        // a cursor at the last key, or past the prefix, gives an empty page
        assert!(e
            .scan_page(b"p/", Some(&[b'p', b'/', 49]), 5)
            .unwrap()
            .is_empty());
        assert!(e.scan_page(b"p/", Some(b"q/"), 5).unwrap().is_empty());
        // a cursor before the prefix starts at the prefix
        assert_eq!(
            e.scan_page(b"p/", Some(b"a"), 2).unwrap()[0].0,
            vec![b'p', b'/', 0]
        );
        // a cursor between keys starts at the next key
        assert_eq!(
            e.scan_page(b"p/", Some(&[b'p', b'/', 4, 9]), 1).unwrap()[0].0,
            vec![b'p', b'/', 5]
        );
        assert!(e.scan_page(b"p/", None, 0).unwrap().is_empty());
    }
}
