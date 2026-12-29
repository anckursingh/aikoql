#![allow(dead_code)] // P1-5b persistent temporal postings ops; wired into context.rs behind IndexPhase gate next.
//! P1-5b (LLD §2) — persistent temporal neighbor postings operations (`mt/`, `mx/`, `mp/`),
//! domain-separated token derivation, atomic `WriteBatch` staging, `predecessor`/`scan_page`
//! seek-based neighbor lookup, and red-team/equivalence tests.
//!
//! Addresses PR #121 review findings **P0-06** and **P0-07**:
//! - `adjacent_in_source` uses `engine.predecessor(&prefix, &self_key)` and
//!   `engine.scan_page(&prefix, Some(&self_key), 1)` (O(log N) seeks on storage engines
//!   supporting them) and reports `examined_entries`.
//! - `shared_entity_neighbors` uses bounded `engine.scan_page(...)` loops with an explicit
//!   `candidate_budget`, filters `exclude_source` **before** truncating to `limit` (**T10**),
//!   and reports `budget_exhausted` explicitly instead of silently truncating.

use super::postings::{
    decode_entity_posting_key, decode_time_posting_key, encode_entity_posting_key,
    encode_posting_reverse_key, encode_time_posting_key, normalize_entity_labels, EntityPostingKey,
    EntityToken, PersistedOwnerScope, SourceToken, TemporalPostingKey, POSTINGS_FORMAT_V1,
    P_MEM_ENTITY, P_MEM_TIME,
};
use super::*;
use crate::storage::store::{StorageEngine, WriteBatch};
use std::collections::{BTreeMap, BTreeSet};

/// Derive an owner-scoped, domain-separated `SourceToken` (never raw `source_id` in keys).
pub fn derive_source_token(scope: &PersistedOwnerScope, source_id: &str) -> SourceToken {
    let mut h = Sha256::new();
    h.update(b"aikoql:posting-source:v1");
    h.update(scope.key_version.to_be_bytes());
    h.update(scope.owner_token);
    h.update((source_id.len() as u32).to_be_bytes());
    h.update(source_id.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finalize());
    SourceToken(out)
}

/// Derive an owner-scoped, domain-separated `EntityToken` from a normalized entity label.
pub fn derive_entity_token(scope: &PersistedOwnerScope, normalized_entity: &str) -> EntityToken {
    let mut h = Sha256::new();
    h.update(b"aikoql:posting-entity:v1");
    h.update(scope.key_version.to_be_bytes());
    h.update(scope.owner_token);
    h.update((normalized_entity.len() as u32).to_be_bytes());
    h.update(normalized_entity.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finalize());
    EntityToken(out)
}

/// Reverse locator stored under `mp/` so erasure removes every `mt/` and `mx/` posting cleanly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReversePostingLocator {
    pub source_token: SourceToken,
    pub observed_ms: u64,
    pub entity_tokens: Vec<EntityToken>,
}

const MAX_ENTITY_TOKENS_PER_LOCATOR: usize = 4_096;
const ENTITY_SCAN_PAGE_SIZE: usize = 64;

pub fn encode_reverse_locator(loc: &ReversePostingLocator) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 32 + 8 + 4 + loc.entity_tokens.len() * 32);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&loc.source_token.0);
    out.extend_from_slice(&loc.observed_ms.to_be_bytes());
    out.extend_from_slice(&(loc.entity_tokens.len() as u32).to_be_bytes());
    for et in &loc.entity_tokens {
        out.extend_from_slice(&et.0);
    }
    out
}

pub fn decode_reverse_locator(raw: &[u8]) -> KResult<ReversePostingLocator> {
    if raw.len() < 1 + 32 + 8 + 4 {
        return Err(KError::Codec("truncated reverse posting locator".into()));
    }
    if raw[0] != POSTINGS_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported reverse posting locator version {}",
            raw[0]
        )));
    }
    let mut src = [0u8; 32];
    src.copy_from_slice(&raw[1..33]);
    let observed_ms = u64::from_be_bytes(raw[33..41].try_into().unwrap());
    let count = u32::from_be_bytes(raw[41..45].try_into().unwrap()) as usize;
    if count > MAX_ENTITY_TOKENS_PER_LOCATOR {
        return Err(KError::Codec(format!(
            "reverse posting locator entity count {count} exceeds cap"
        )));
    }
    let body = &raw[45..];
    if body.len() != count * 32 {
        return Err(KError::Codec(
            "invalid length or trailing bytes in reverse posting locator".into(),
        ));
    }
    let mut entity_tokens = Vec::with_capacity(count);
    for chunk in body.as_chunks::<32>().0 {
        entity_tokens.push(EntityToken(*chunk));
    }
    Ok(ReversePostingLocator {
        source_token: SourceToken(src),
        observed_ms,
        entity_tokens,
    })
}

/// Prefix for scanning one owner+source chronological posting list.
pub fn time_source_prefix(
    generation: u64,
    scope: &PersistedOwnerScope,
    source_token: &SourceToken,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_TIME.len() + 1 + 8 + 4 + 32 + 32);
    out.extend_from_slice(P_MEM_TIME);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out.extend_from_slice(&source_token.0);
    out
}

/// Prefix for scanning one owner+entity bridge posting list.
pub fn entity_posting_prefix(
    generation: u64,
    scope: &PersistedOwnerScope,
    entity_token: &EntityToken,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_ENTITY.len() + 1 + 8 + 4 + 32 + 32);
    out.extend_from_slice(P_MEM_ENTITY);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out.extend_from_slice(&entity_token.0);
    out
}

/// Stage `mt/`, `mx/`, and `mp/` writes into `batch` for one memory observation.
/// Stores `source_token` as the `mx/` posting value so cross-source filtering happens
/// **before** limiting (P0-07).
pub fn stage_posting_put(
    batch: &mut WriteBatch,
    generation: u64,
    scope: &PersistedOwnerScope,
    source_id: &str,
    observed_ms: u64,
    koid: &KOID,
    raw_entities: &[&str],
) {
    let source_token = derive_source_token(scope, source_id);
    let t_key = encode_time_posting_key(&TemporalPostingKey {
        generation,
        scope: *scope,
        source_token,
        observed_ms,
        koid: *koid,
    });
    batch.puts.push((t_key, Vec::new()));

    let norm_entities = normalize_entity_labels(raw_entities.iter().copied());
    let mut entity_tokens = Vec::with_capacity(norm_entities.len());
    for label in norm_entities {
        let et = derive_entity_token(scope, &label);
        entity_tokens.push(et);
        let e_key = encode_entity_posting_key(&EntityPostingKey {
            generation,
            scope: *scope,
            entity_token: et,
            observed_ms,
            koid: *koid,
        });
        batch.puts.push((e_key, source_token.0.to_vec()));
    }

    let rev_key = encode_posting_reverse_key(generation, scope, koid);
    let rev_val = encode_reverse_locator(&ReversePostingLocator {
        source_token,
        observed_ms,
        entity_tokens,
    });
    batch.puts.push((rev_key, rev_val));
}

/// Stage removal of `mt/`, every `mx/`, and `mp/` into `batch` for an erased KOID.
pub fn stage_posting_delete(
    engine: &dyn StorageEngine,
    batch: &mut WriteBatch,
    generation: u64,
    scope: &PersistedOwnerScope,
    koid: &KOID,
) -> KResult<bool> {
    let rev_key = encode_posting_reverse_key(generation, scope, koid);
    let Some(raw_rev) = engine.get(&rev_key)? else {
        return Ok(false);
    };
    let loc = decode_reverse_locator(&raw_rev)?;
    batch
        .dels
        .push(encode_time_posting_key(&TemporalPostingKey {
            generation,
            scope: *scope,
            source_token: loc.source_token,
            observed_ms: loc.observed_ms,
            koid: *koid,
        }));
    for et in loc.entity_tokens {
        batch
            .dels
            .push(encode_entity_posting_key(&EntityPostingKey {
                generation,
                scope: *scope,
                entity_token: et,
                observed_ms: loc.observed_ms,
                koid: *koid,
            }));
    }
    batch.dels.push(rev_key);
    Ok(true)
}

/// Result of a seek-based `adjacent_in_source` lookup, including examined storage entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdjacentResult {
    pub prev: Option<KOID>,
    pub next: Option<KOID>,
    pub examined_entries: usize,
}

/// Input parameters for seek-based chronological neighbor lookup.
pub struct AdjacentQuery<'a> {
    pub generation: u64,
    pub scope: &'a PersistedOwnerScope,
    pub source_token: &'a SourceToken,
    pub observed_ms: u64,
    pub koid: &'a KOID,
    pub from_ms: Option<u64>,
    pub before_ms: Option<u64>,
}

/// Seek `(prev, next)` chronological neighbors using `predecessor` and `scan_page(..., 1)`
/// so storage work does not scan the entire source posting list (P0-06).
pub fn adjacent_in_source(
    engine: &dyn StorageEngine,
    q: &AdjacentQuery<'_>,
) -> KResult<AdjacentResult> {
    let prefix = time_source_prefix(q.generation, q.scope, q.source_token);
    let self_key = encode_time_posting_key(&TemporalPostingKey {
        generation: q.generation,
        scope: *q.scope,
        source_token: *q.source_token,
        observed_ms: q.observed_ms,
        koid: *q.koid,
    });
    let mut examined_entries = 0usize;

    // `StorageEngine::predecessor` is inclusive (`<= at`), so decrement the fixed-width
    // (observed_ms BE64 | KOID 16B) tail to seek strictly before `self_key`.
    let mut prev_bound = self_key.clone();
    let suffix_start = prefix.len();
    let mut borrowed = true;
    for b in prev_bound[suffix_start..].iter_mut().rev() {
        if *b > 0 {
            *b -= 1;
            borrowed = false;
            break;
        }
        *b = 0xFF;
    }

    let prev = if borrowed {
        None
    } else {
        match engine.predecessor(&prefix, &prev_bound)? {
            Some((k, _)) => {
                examined_entries += 1;
                let decoded = decode_time_posting_key(&k)?;
                if q.from_ms.is_some_and(|at| decoded.observed_ms < at)
                    || q.before_ms.is_some_and(|at| decoded.observed_ms >= at)
                {
                    None
                } else {
                    Some(decoded.koid)
                }
            }
            None => None,
        }
    };

    let next_rows = engine.scan_page(&prefix, Some(&self_key), 1)?;
    let next = match next_rows.into_iter().next() {
        Some((k, _)) => {
            examined_entries += 1;
            let decoded = decode_time_posting_key(&k)?;
            if q.from_ms.is_some_and(|at| decoded.observed_ms < at)
                || q.before_ms.is_some_and(|at| decoded.observed_ms >= at)
            {
                None
            } else {
                Some(decoded.koid)
            }
        }
        None => None,
    };

    Ok(AdjacentResult {
        prev,
        next,
        examined_entries,
    })
}

/// Result of a budgeted `shared_entity_neighbors` query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedNeighborsResult {
    pub neighbors: Vec<(KOID, usize)>,
    pub examined_entries: usize,
    pub budget_exhausted: bool,
}

/// Input parameters for budgeted, source-filtered entity-bridge lookup.
pub struct SharedEntityQuery<'a> {
    pub generation: u64,
    pub scope: &'a PersistedOwnerScope,
    pub anchor_koid: &'a KOID,
    pub anchor_observed_ms: u64,
    pub entity_tokens: &'a [EntityToken],
    pub from_ms: Option<u64>,
    pub before_ms: Option<u64>,
    /// Optional source excluded **before** limiting (prevents same-source starvation — P0-07 / T10).
    pub exclude_source: Option<&'a SourceToken>,
    pub exclude_koids: &'a BTreeSet<KOID>,
    pub candidate_budget: usize,
    pub limit: usize,
}

/// Retrieve up to `limit` entity-bridge candidates via paged `scan_page` reads bounded by
/// `candidate_budget`. Applies time bounds, `exclude_koids`, and `exclude_source` **before**
/// ranking and truncating to `limit` (P0-06, P0-07).
pub fn shared_entity_neighbors(
    engine: &dyn StorageEngine,
    q: &SharedEntityQuery<'_>,
) -> KResult<SharedNeighborsResult> {
    let mut counts: BTreeMap<KOID, (usize, u64)> = BTreeMap::new();
    let mut examined_entries = 0usize;
    let mut budget_exhausted = false;

    // R2-07: deduplicate entity tokens deterministically before scanning postings.
    let unique_tokens: BTreeSet<EntityToken> = q.entity_tokens.iter().copied().collect();

    'entities: for et in unique_tokens {
        let prefix = entity_posting_prefix(q.generation, q.scope, &et);
        // R2-07: seek directly to `from_ms` when provided so older postings are never consumed.
        let mut after: Option<Vec<u8>> = q.from_ms.and_then(|from| {
            let prev_ms = from.checked_sub(1)?;
            let mut seek = Vec::with_capacity(prefix.len() + 8 + 16);
            seek.extend_from_slice(&prefix);
            seek.extend_from_slice(&prev_ms.to_be_bytes());
            seek.extend_from_slice(&[0xFF; 16]);
            Some(seek)
        });
        loop {
            let remaining = q.candidate_budget.saturating_sub(examined_entries);
            if remaining == 0 {
                budget_exhausted = true;
                break 'entities;
            }
            let page_limit = remaining.min(ENTITY_SCAN_PAGE_SIZE);
            let rows = engine.scan_page(&prefix, after.as_deref(), page_limit)?;
            if rows.is_empty() {
                break;
            }
            let exhausted_prefix = rows.len() < page_limit;
            let mut done_entity = false;
            for (k, v) in rows {
                examined_entries += 1;
                after = Some(k.clone());
                let decoded = decode_entity_posting_key(&k)?;
                if q.before_ms.is_some_and(|at| decoded.observed_ms >= at) {
                    // Keys are ordered by observed_ms BE64 within this entity prefix.
                    done_entity = true;
                    break;
                }
                // R2-05: validate source token length strictly on every posting row.
                if v.len() != 32 {
                    return Err(KError::Codec(format!(
                        "malformed entity posting source token length {} (expected 32)",
                        v.len()
                    )));
                }
                if decoded.koid == *q.anchor_koid || q.exclude_koids.contains(&decoded.koid) {
                    continue;
                }
                if let Some(ex_src) = q.exclude_source {
                    if v.as_slice() == ex_src.0.as_slice() {
                        continue; // Cross-source filter BEFORE limiting (P0-07 / T10).
                    }
                }
                if q.from_ms.is_some_and(|at| decoded.observed_ms < at) {
                    continue;
                }
                let delta = decoded.observed_ms.abs_diff(q.anchor_observed_ms);
                counts
                    .entry(decoded.koid)
                    .and_modify(|(c, _)| *c += 1)
                    .or_insert((1, delta));
            }
            if exhausted_prefix || done_entity {
                break;
            }
        }
    }

    let mut ranked: Vec<(KOID, usize, u64)> =
        counts.into_iter().map(|(k, (c, d))| (k, c, d)).collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(q.limit);
    Ok(SharedNeighborsResult {
        neighbors: ranked.into_iter().map(|(k, c, _)| (k, c)).collect(),
        examined_entries,
        budget_exhausted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::store::MemoryEngine;

    fn scope(tag: u8) -> PersistedOwnerScope {
        PersistedOwnerScope {
            key_version: 1,
            owner_token: [tag; 32],
        }
    }

    #[test]
    fn adjacent_seek_examines_at_most_two_entries_even_in_large_list() {
        let engine = MemoryEngine::new();
        let alice = scope(0xA1);
        let mut b = WriteBatch::default();
        for i in 1u64..=500 {
            stage_posting_put(
                &mut b,
                1,
                &alice,
                "slack",
                i * 10,
                &KOID((i as u128).to_be_bytes()),
                &[],
            );
        }
        engine.write_batch(&b).unwrap();

        let src_slack = derive_source_token(&alice, "slack");
        let res = adjacent_in_source(
            &engine,
            &AdjacentQuery {
                generation: 1,
                scope: &alice,
                source_token: &src_slack,
                observed_ms: 2_500,
                koid: &KOID(250u128.to_be_bytes()),
                from_ms: None,
                before_ms: None,
            },
        )
        .unwrap();
        assert_eq!(res.prev, Some(KOID(249u128.to_be_bytes())));
        assert_eq!(res.next, Some(KOID(251u128.to_be_bytes())));
        assert_eq!(
            res.examined_entries, 2,
            "must seek directly instead of scanning 500 entries"
        );
    }

    #[test]
    fn t10_cross_source_filter_runs_before_limiting() {
        // Same-source Slack candidate shares 2 entities; cross-source Email candidate shares 1.
        // With exclude_source=slack and limit=1, Email MUST be returned (never starved by Slack).
        let engine = MemoryEngine::new();
        let alice = scope(0xB1);
        let k_anchor = KOID(1u128.to_be_bytes());
        let k_slack = KOID(2u128.to_be_bytes());
        let k_email = KOID(3u128.to_be_bytes());

        let mut b = WriteBatch::default();
        stage_posting_put(
            &mut b,
            1,
            &alice,
            "slack",
            100,
            &k_anchor,
            &["alice", "device-x"],
        );
        stage_posting_put(
            &mut b,
            1,
            &alice,
            "slack",
            110,
            &k_slack,
            &["alice", "device-x"],
        );
        stage_posting_put(&mut b, 1, &alice, "email", 120, &k_email, &["alice"]);
        engine.write_batch(&b).unwrap();

        let src_slack = derive_source_token(&alice, "slack");
        let et_alice = derive_entity_token(&alice, "alice");
        let et_dev = derive_entity_token(&alice, "device-x");
        let res = shared_entity_neighbors(
            &engine,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &k_anchor,
                anchor_observed_ms: 100,
                entity_tokens: &[et_alice, et_dev],
                from_ms: None,
                before_ms: None,
                exclude_source: Some(&src_slack),
                exclude_koids: &BTreeSet::new(),
                candidate_budget: 100,
                limit: 1,
            },
        )
        .unwrap();
        assert_eq!(res.neighbors, vec![(k_email, 1)]);
        assert!(!res.budget_exhausted);

        // Tight budget explicitly flags budget_exhausted.
        let tight = shared_entity_neighbors(
            &engine,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &k_anchor,
                anchor_observed_ms: 100,
                entity_tokens: &[et_alice, et_dev],
                from_ms: None,
                before_ms: None,
                exclude_source: None,
                exclude_koids: &BTreeSet::new(),
                candidate_budget: 1,
                limit: 10,
            },
        )
        .unwrap();
        assert!(tight.budget_exhausted);
        assert_eq!(tight.examined_entries, 1);
    }

    #[test]
    fn red_team_cross_owner_isolation_and_locator_corruption() {
        let engine = MemoryEngine::new();
        let victim = scope(0x11);
        let attacker = scope(0x22);
        let kv = KOID(10u128.to_be_bytes());
        let ka = KOID(20u128.to_be_bytes());

        let mut b = WriteBatch::default();
        stage_posting_put(
            &mut b,
            1,
            &victim,
            "shared-src",
            500,
            &kv,
            &["secret-entity"],
        );
        engine.write_batch(&b).unwrap();

        let atk_src = derive_source_token(&attacker, "shared-src");
        let atk_ent = derive_entity_token(&attacker, "secret-entity");
        let adj = adjacent_in_source(
            &engine,
            &AdjacentQuery {
                generation: 1,
                scope: &attacker,
                source_token: &atk_src,
                observed_ms: 500,
                koid: &ka,
                from_ms: None,
                before_ms: None,
            },
        )
        .unwrap();
        assert_eq!((adj.prev, adj.next), (None, None));
        assert!(shared_entity_neighbors(
            &engine,
            &SharedEntityQuery {
                generation: 1,
                scope: &attacker,
                anchor_koid: &ka,
                anchor_observed_ms: 500,
                entity_tokens: &[atk_ent],
                from_ms: None,
                before_ms: None,
                exclude_source: None,
                exclude_koids: &BTreeSet::new(),
                candidate_budget: 100,
                limit: 10,
            },
        )
        .unwrap()
        .neighbors
        .is_empty());

        // Delete removes mt/, mx/, and mp/ cleanly.
        let mut del = WriteBatch::default();
        assert!(stage_posting_delete(&engine, &mut del, 1, &victim, &kv).unwrap());
        engine.write_batch(&del).unwrap();
        let v_ent = derive_entity_token(&victim, "secret-entity");
        assert!(engine
            .scan(&entity_posting_prefix(1, &victim, &v_ent))
            .unwrap()
            .is_empty());

        // Corrupted / bombed / trailing-byte reverse locators fail loudly.
        assert!(decode_reverse_locator(&[]).is_err());
        let mut bomb = vec![POSTINGS_FORMAT_V1];
        bomb.extend_from_slice(&[0u8; 32]);
        bomb.extend_from_slice(&0u64.to_be_bytes());
        bomb.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_reverse_locator(&bomb).is_err());
    }

    /// R2-04: storage-level wrapper measuring actual calls and yielded rows below the query helper.
    struct CountingEngine {
        inner: MemoryEngine,
        scan_calls: std::sync::atomic::AtomicUsize,
        scan_page_calls: std::sync::atomic::AtomicUsize,
        predecessor_calls: std::sync::atomic::AtomicUsize,
        rows_yielded: std::sync::atomic::AtomicUsize,
    }

    impl CountingEngine {
        fn new(inner: MemoryEngine) -> Self {
            Self {
                inner,
                scan_calls: std::sync::atomic::AtomicUsize::new(0),
                scan_page_calls: std::sync::atomic::AtomicUsize::new(0),
                predecessor_calls: std::sync::atomic::AtomicUsize::new(0),
                rows_yielded: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl StorageEngine for CountingEngine {
        fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.scan_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let rows = self.inner.scan(prefix)?;
            self.rows_yielded
                .fetch_add(rows.len(), std::sync::atomic::Ordering::Relaxed);
            Ok(rows)
        }
        fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
            self.predecessor_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let row = self.inner.predecessor(prefix, at)?;
            if row.is_some() {
                self.rows_yielded
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(row)
        }
        fn scan_page(
            &self,
            prefix: &[u8],
            after: Option<&[u8]>,
            limit: usize,
        ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.scan_page_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let rows = self.inner.scan_page(prefix, after, limit)?;
            self.rows_yielded
                .fetch_add(rows.len(), std::sync::atomic::Ordering::Relaxed);
            Ok(rows)
        }
        fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
            self.inner.write_batch(batch)
        }
    }

    #[test]
    fn r2_04_r2_05_r2_07_storage_counters_seek_window_dedup_and_malformed_token() {
        use std::sync::atomic::Ordering::Relaxed;
        let inner = MemoryEngine::new();
        let alice = scope(0xC1);
        let mut b = WriteBatch::default();
        for i in 1u64..=1_000 {
            stage_posting_put(
                &mut b,
                1,
                &alice,
                "slack",
                i * 10,
                &KOID((i as u128).to_be_bytes()),
                &["common"],
            );
        }
        inner.write_batch(&b).unwrap();
        let counted = CountingEngine::new(inner);

        // R2-04: adjacent_in_source on 1,000-entry list -> 0 scans, 1 predecessor, 1 scan_page, 2 rows.
        let src_slack = derive_source_token(&alice, "slack");
        let adj = adjacent_in_source(
            &counted,
            &AdjacentQuery {
                generation: 1,
                scope: &alice,
                source_token: &src_slack,
                observed_ms: 5_000,
                koid: &KOID(500u128.to_be_bytes()),
                from_ms: None,
                before_ms: None,
            },
        )
        .unwrap();
        assert_eq!(adj.prev, Some(KOID(499u128.to_be_bytes())));
        assert_eq!(adj.next, Some(KOID(501u128.to_be_bytes())));
        assert_eq!(counted.scan_calls.load(Relaxed), 0);
        assert_eq!(counted.predecessor_calls.load(Relaxed), 1);
        assert_eq!(counted.scan_page_calls.load(Relaxed), 1);
        assert_eq!(counted.rows_yielded.load(Relaxed), 2);

        // R2-07: duplicate entity tokens + from_ms seek skip all 899 earlier postings!
        let et_common = derive_entity_token(&alice, "common");
        let shared = shared_entity_neighbors(
            &counted,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &KOID(905u128.to_be_bytes()),
                anchor_observed_ms: 9_050,
                entity_tokens: &[et_common, et_common, et_common], // duplicated intentionally
                from_ms: Some(9_000),
                before_ms: Some(9_030),
                exclude_source: None,
                exclude_koids: &BTreeSet::new(),
                candidate_budget: 100,
                limit: 10,
            },
        )
        .unwrap();
        // Should see ONLY 9000, 9010, 9020 (stopped at 9030) — never rows 1..899!
        assert_eq!(shared.neighbors.len(), 3);
        assert_eq!(shared.examined_entries, 4);

        // R2-05: malformed mx/ source token length fails loudly.
        let mut bad_batch = WriteBatch::default();
        bad_batch.puts.push((
            encode_entity_posting_key(&EntityPostingKey {
                generation: 1,
                scope: alice,
                entity_token: et_common,
                observed_ms: 9_005,
                koid: KOID(9999u128.to_be_bytes()),
            }),
            vec![1, 2, 3], // invalid length != 32
        ));
        counted.write_batch(&bad_batch).unwrap();
        let err = shared_entity_neighbors(
            &counted,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &KOID(905u128.to_be_bytes()),
                anchor_observed_ms: 9_050,
                entity_tokens: &[et_common],
                from_ms: Some(9_000),
                before_ms: Some(9_030),
                exclude_source: None,
                exclude_koids: &BTreeSet::new(),
                candidate_budget: 100,
                limit: 10,
            },
        )
        .expect_err("malformed source token length must fail loudly");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("source token length")));
    }
}
