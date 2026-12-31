#![allow(dead_code)] // P1-5b persistent temporal postings ops; wired into context.rs behind IndexPhase gate next.
//! P1-5b (LLD §2) — persistent temporal neighbor postings operations (`mt/`, `mte/`, `mp/`),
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

/// Reverse locator stored under `mp/` so erasure removes every `mt/` and `mte/` posting cleanly.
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

/// Stage `mt/`, `mte/`, and `mp/` writes into `batch` for one memory observation.
/// Stores `source_token` as the `mte/` posting value so cross-source filtering happens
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

/// Stage one complete locator's deletions if they fit the remaining row budget.
pub fn stage_posting_delete(
    engine: &dyn StorageEngine,
    batch: &mut WriteBatch,
    generation: u64,
    scope: &PersistedOwnerScope,
    koid: &KOID,
    remaining_rows: usize,
) -> KResult<bool> {
    let rev_key = encode_posting_reverse_key(generation, scope, koid);
    let Some(raw_rev) = engine.get(&rev_key)? else {
        return Ok(false);
    };
    let loc = decode_reverse_locator(&raw_rev)?;
    if loc.entity_tokens.len() + 2 > remaining_rows {
        return Ok(false);
    }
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesiredPosting {
    source_token: SourceToken,
    observed_ms: u64,
    entity_tokens: Vec<EntityToken>,
}

struct PendingPostingEntry {
    /// Committed reverse locator read from storage at most once per KOID.
    original: Option<ReversePostingLocator>,
    /// Final desired state at transaction commit (`None` = deleted/erased).
    desired: Option<DesiredPosting>,
}

/// Transaction-local posting mutation coordinator (R2-06).
///
/// Tracks the initial committed reverse locator and final desired posting state for every
/// mutated KOID so sequences like insert→delete, delete→reinsert, duplicate insert, source/
/// timestamp/entity changes, and repeated mutations emit **no** orphan `mt/` or `mte/` postings
/// and always leave `mp/` consistent.
pub struct PostingMutationContext {
    generation: u64,
    scope: PersistedOwnerScope,
    entries: BTreeMap<KOID, PendingPostingEntry>,
}

impl PostingMutationContext {
    pub fn new(generation: u64, scope: PersistedOwnerScope) -> Self {
        Self {
            generation,
            scope,
            entries: BTreeMap::new(),
        }
    }

    fn load_entry(
        &mut self,
        engine: &dyn StorageEngine,
        koid: &KOID,
    ) -> KResult<&mut PendingPostingEntry> {
        if !self.entries.contains_key(koid) {
            let rev_key = encode_posting_reverse_key(self.generation, &self.scope, koid);
            let original = match engine.get(&rev_key)? {
                Some(raw) => Some(decode_reverse_locator(&raw)?),
                None => None,
            };
            let desired = original.as_ref().map(|loc| DesiredPosting {
                source_token: loc.source_token,
                observed_ms: loc.observed_ms,
                entity_tokens: loc.entity_tokens.clone(),
            });
            self.entries
                .insert(*koid, PendingPostingEntry { original, desired });
        }
        Ok(self.entries.get_mut(koid).expect("inserted above"))
    }

    /// Stage an insert or full replacement (source/timestamp/entities) for `koid`.
    pub fn put(
        &mut self,
        engine: &dyn StorageEngine,
        koid: &KOID,
        source_id: &str,
        observed_ms: u64,
        raw_entities: &[&str],
    ) -> KResult<()> {
        let source_token = derive_source_token(&self.scope, source_id);
        let norm_entities = normalize_entity_labels(raw_entities.iter().copied());
        let entity_tokens: Vec<EntityToken> = norm_entities
            .into_iter()
            .map(|label| derive_entity_token(&self.scope, &label))
            .collect();
        let entry = self.load_entry(engine, koid)?;
        entry.desired = Some(DesiredPosting {
            source_token,
            observed_ms,
            entity_tokens,
        });
        Ok(())
    }

    /// Stage deletion / erasure for `koid`. Returns `true` if a posting existed either in
    /// committed storage or in pending transaction state.
    pub fn delete(&mut self, engine: &dyn StorageEngine, koid: &KOID) -> KResult<bool> {
        let entry = self.load_entry(engine, koid)?;
        let existed = entry.desired.is_some();
        entry.desired = None;
        Ok(existed)
    }

    /// Emit net deletes (excluding any key overwritten by a put) and net puts into `batch`.
    /// This avoids `puts`-before-`dels` engines erasing a replaced `mt/`, `mte/`, or `mp/` key.
    pub fn finalize(self, batch: &mut WriteBatch) {
        let mut dels: Vec<Vec<u8>> = Vec::new();
        let mut puts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut put_keys: BTreeSet<Vec<u8>> = BTreeSet::new();

        for (koid, entry) in self.entries {
            if let Some(new) = entry.desired {
                let t_key = encode_time_posting_key(&TemporalPostingKey {
                    generation: self.generation,
                    scope: self.scope,
                    source_token: new.source_token,
                    observed_ms: new.observed_ms,
                    koid,
                });
                put_keys.insert(t_key.clone());
                puts.push((t_key, Vec::new()));

                for et in &new.entity_tokens {
                    let e_key = encode_entity_posting_key(&EntityPostingKey {
                        generation: self.generation,
                        scope: self.scope,
                        entity_token: *et,
                        observed_ms: new.observed_ms,
                        koid,
                    });
                    put_keys.insert(e_key.clone());
                    puts.push((e_key, new.source_token.0.to_vec()));
                }

                let rev_key = encode_posting_reverse_key(self.generation, &self.scope, &koid);
                let rev_val = encode_reverse_locator(&ReversePostingLocator {
                    source_token: new.source_token,
                    observed_ms: new.observed_ms,
                    entity_tokens: new.entity_tokens,
                });
                put_keys.insert(rev_key.clone());
                puts.push((rev_key, rev_val));
            }
            if let Some(old) = entry.original {
                dels.push(encode_time_posting_key(&TemporalPostingKey {
                    generation: self.generation,
                    scope: self.scope,
                    source_token: old.source_token,
                    observed_ms: old.observed_ms,
                    koid,
                }));
                for et in old.entity_tokens {
                    dels.push(encode_entity_posting_key(&EntityPostingKey {
                        generation: self.generation,
                        scope: self.scope,
                        entity_token: et,
                        observed_ms: old.observed_ms,
                        koid,
                    }));
                }
                dels.push(encode_posting_reverse_key(
                    self.generation,
                    &self.scope,
                    &koid,
                ));
            }
        }
        batch
            .dels
            .extend(dels.into_iter().filter(|k| !put_keys.contains(k)));
        batch.puts.extend(puts);
    }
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

/// Result of a budgeted `shared_entity_neighbors` query with separate accounting (R3-03).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedNeighborsResult {
    pub neighbors: Vec<(KOID, usize)>,
    /// Legacy alias matching `evaluated_rows`.
    pub examined_entries: usize,
    /// Total rows returned by `engine.scan_page(...)` before early `before_ms` stopping.
    pub fetched_rows: usize,
    /// Total rows decoded and evaluated against query predicates.
    pub evaluated_rows: usize,
    /// Total evaluated rows passing anchor, exclude_koids, exclude_source, and time bounds.
    pub eligible_rows: usize,
    /// Final number of rows returned after distinct-source filtering and `limit`.
    pub returned_rows: usize,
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
    /// When `true`, select at most one neighbor per source **before** truncating to `limit`,
    /// matching `context.rs` `TemporalGraph::entity_links` (R2-05).
    pub distinct_sources: bool,
    pub candidate_budget: usize,
    pub limit: usize,
}

/// Retrieve up to `limit` entity-bridge candidates via fair round-robin `scan_page` reads
/// bounded by `candidate_budget`. Applies time bounds, `exclude_koids`, `exclude_source`, and
/// optional `distinct_sources` **before** truncating to `limit` (P0-06, P0-07, R2-05, R2-07, R3-03).
pub fn shared_entity_neighbors(
    engine: &dyn StorageEngine,
    q: &SharedEntityQuery<'_>,
) -> KResult<SharedNeighborsResult> {
    const ENTITY_FAIR_QUANTUM: usize = 8;

    let mut counts: BTreeMap<KOID, (usize, u64, SourceToken)> = BTreeMap::new();
    let mut fetched_rows = 0usize;
    let mut evaluated_rows = 0usize;
    let mut eligible_rows = 0usize;
    let mut budget_exhausted = false;

    // R2-07: deduplicate entity tokens deterministically before scanning postings.
    let unique_tokens: BTreeSet<EntityToken> = q.entity_tokens.iter().copied().collect();
    struct EntityCursor {
        prefix: Vec<u8>,
        after: Option<Vec<u8>>,
        done: bool,
    }
    let mut cursors: Vec<EntityCursor> = unique_tokens
        .into_iter()
        .map(|et| {
            let prefix = entity_posting_prefix(q.generation, q.scope, &et);
            // R2-07: seek directly to `from_ms` when provided so older postings are never consumed.
            let after = q.from_ms.and_then(|from| {
                let prev_ms = from.checked_sub(1)?;
                let mut seek = Vec::with_capacity(prefix.len() + 8 + 16);
                seek.extend_from_slice(&prefix);
                seek.extend_from_slice(&prev_ms.to_be_bytes());
                seek.extend_from_slice(&[0xFF; 16]);
                Some(seek)
            });
            EntityCursor {
                prefix,
                after,
                done: false,
            }
        })
        .collect();

    // Fair round-robin with adaptive quantum (R2-07, R4-01): under tight budgets, scale quantum
    // down to `remaining / active` (min 1) so every active entity list gets a turn before a single
    // hot posting list can consume the entire budget.
    let max_quantum = ENTITY_FAIR_QUANTUM.min(ENTITY_SCAN_PAGE_SIZE);
    while cursors.iter().any(|c| !c.done) {
        let active = cursors.iter().filter(|c| !c.done).count().max(1);
        let round_remaining = q.candidate_budget.saturating_sub(evaluated_rows);
        if round_remaining == 0 {
            budget_exhausted = true;
            break;
        }
        let quantum = (round_remaining / active).clamp(1, max_quantum);
        let mut made_progress = false;
        for c in &mut cursors {
            if c.done {
                continue;
            }
            let remaining = q.candidate_budget.saturating_sub(evaluated_rows);
            if remaining == 0 {
                budget_exhausted = true;
                break;
            }
            let page_limit = remaining.min(quantum);
            let rows = engine.scan_page(&c.prefix, c.after.as_deref(), page_limit)?;
            fetched_rows += rows.len();
            if rows.is_empty() {
                c.done = true;
                continue;
            }
            made_progress = true;
            let exhausted_prefix = rows.len() < page_limit;
            for (k, v) in rows {
                evaluated_rows += 1;
                c.after = Some(k.clone());
                let decoded = decode_entity_posting_key(&k)?;
                if q.before_ms.is_some_and(|at| decoded.observed_ms >= at) {
                    // Keys are ordered by observed_ms BE64 within this entity prefix.
                    c.done = true;
                    break;
                }
                // R2-05: validate source token length strictly on every posting row.
                if v.len() != 32 {
                    return Err(KError::Codec(format!(
                        "malformed entity posting source token length {} (expected 32)",
                        v.len()
                    )));
                }
                let mut src_arr = [0u8; 32];
                src_arr.copy_from_slice(&v);
                let src_token = SourceToken(src_arr);
                if decoded.koid == *q.anchor_koid || q.exclude_koids.contains(&decoded.koid) {
                    continue;
                }
                if let Some(ex_src) = q.exclude_source {
                    if src_token == *ex_src {
                        continue; // Cross-source filter BEFORE limiting (P0-07 / T10).
                    }
                }
                if q.from_ms.is_some_and(|at| decoded.observed_ms < at) {
                    continue;
                }
                eligible_rows += 1;
                let delta = decoded.observed_ms.abs_diff(q.anchor_observed_ms);
                match counts.get_mut(&decoded.koid) {
                    Some((cnt, _, existing_src)) => {
                        if *existing_src != src_token {
                            return Err(KError::Codec(
                                "inconsistent source token across entity postings for KOID".into(),
                            ));
                        }
                        *cnt += 1;
                    }
                    None => {
                        counts.insert(decoded.koid, (1, delta, src_token));
                    }
                }
            }
            if exhausted_prefix {
                c.done = true;
            }
        }
        if budget_exhausted || !made_progress {
            break;
        }
    }

    let mut ranked: Vec<(KOID, usize, u64, SourceToken)> = counts
        .into_iter()
        .map(|(k, (c, d, s))| (k, c, d, s))
        .collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut seen_sources = BTreeSet::new();
    let neighbors: Vec<(KOID, usize)> = ranked
        .into_iter()
        .filter(|(_, _, _, src)| !q.distinct_sources || seen_sources.insert(*src))
        .take(q.limit)
        .map(|(k, c, _, _)| (k, c))
        .collect();
    let returned_rows = neighbors.len();
    Ok(SharedNeighborsResult {
        neighbors,
        examined_entries: evaluated_rows,
        fetched_rows,
        evaluated_rows,
        eligible_rows,
        returned_rows,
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
                distinct_sources: false,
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
                distinct_sources: false,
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
                distinct_sources: false,
                candidate_budget: 100,
                limit: 10,
            },
        )
        .unwrap()
        .neighbors
        .is_empty());

        // Delete removes mt/, mte/, and mp/ cleanly.
        let mut del = WriteBatch::default();
        assert!(!stage_posting_delete(&engine, &mut del, 1, &victim, &kv, 2).unwrap());
        assert!(del.is_empty());
        assert!(stage_posting_delete(&engine, &mut del, 1, &victim, &kv, 3).unwrap());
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
                distinct_sources: false,
                candidate_budget: 100,
                limit: 10,
            },
        )
        .unwrap();
        // Should see ONLY 9000, 9010, 9020 (stopped at 9030) — never rows 1..899!
        assert_eq!(shared.neighbors.len(), 3);
        assert_eq!(shared.examined_entries, 4);

        // R2-05: malformed mte/ source token length fails loudly.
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
                distinct_sources: false,
                candidate_budget: 100,
                limit: 10,
            },
        )
        .expect_err("malformed source token length must fail loudly");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("source token length")));
    }

    fn make_mem_ko(id: u128, source: &str, observed_ms: u64, entities: &[&str]) -> KnowledgeObject {
        let mut ko = KnowledgeObject::new(
            KOID(id.to_be_bytes()),
            Metadata {
                type_name: MEMORY_EVIDENCE_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "alice".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties
            .insert("content".into(), Value::Text(format!("obs-{id}")));
        ko.properties
            .insert("source_id".into(), Value::Text(source.into()));
        ko.properties
            .insert("observed_at_ms".into(), Value::Int(observed_ms as i64));
        ko.properties.insert(
            "entities".into(),
            Value::List(
                entities
                    .iter()
                    .map(|e| Value::Text((*e).to_string()))
                    .collect(),
            ),
        );
        ko
    }

    /// R2-05: Execute the real `context.rs` `TemporalGraph::entity_links` as an independent
    /// differential oracle verifying distinct-source selection before truncation.
    #[test]
    fn r2_05_differential_oracle_matches_temporal_graph_distinct_sources() {
        let engine = MemoryEngine::new();
        let alice = scope(0xD1);
        let spec = vec![
            (1u128, "slack", 100u64, vec!["alpha", "beta", "gamma"]), // anchor
            (2, "slack", 110, vec!["alpha", "beta", "gamma"]),        // same source -> excluded
            (3, "email", 105, vec!["alpha", "beta"]),                 // email #1 (rank 1)
            (4, "email", 108, vec!["alpha", "beta"]), // email #2 (same source, deduped!)
            (5, "notes", 120, vec!["alpha"]),         // notes #1 (rank 2 after distinct-source)
        ];

        let mut b = WriteBatch::default();
        let mut objects = Vec::new();
        for (id, src, ts, ents) in &spec {
            stage_posting_put(&mut b, 1, &alice, src, *ts, &KOID(id.to_be_bytes()), ents);
            objects.push(make_mem_ko(*id, src, *ts, ents));
        }
        engine.write_batch(&b).unwrap();

        let query = super::super::context::MemoryContextQuery {
            anchor_koid: KOID(1u128.to_be_bytes()).to_hex(),
            max_hops: 1,
            max_nodes: 10,
            entity_branches: 2,
            observed_from_ms: Some(90),
            observed_before_ms: Some(200),
        };
        let oracle = super::super::context::oracle_entity_links_for_test(
            objects,
            &query,
            KOID(1u128.to_be_bytes()),
            2,
        )
        .unwrap();

        let et_a = derive_entity_token(&alice, "alpha");
        let et_b = derive_entity_token(&alice, "beta");
        let et_c = derive_entity_token(&alice, "gamma");
        let src_slack = derive_source_token(&alice, "slack");
        let postings = shared_entity_neighbors(
            &engine,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &KOID(1u128.to_be_bytes()),
                anchor_observed_ms: 100,
                entity_tokens: &[et_a, et_b, et_c],
                from_ms: Some(90),
                before_ms: Some(200),
                exclude_source: Some(&src_slack),
                exclude_koids: &BTreeSet::new(),
                distinct_sources: true,
                candidate_budget: 100,
                limit: 2,
            },
        )
        .unwrap();

        let got: Vec<KOID> = postings.neighbors.into_iter().map(|(k, _)| k).collect();
        assert_eq!(got, oracle);
        assert_eq!(
            got,
            vec![KOID(3u128.to_be_bytes()), KOID(5u128.to_be_bytes())],
            "distinct-source selection must pick email #1 and notes #1, not two emails"
        );
    }

    /// R2-06: Verify PostingMutationContext across insert→delete, delete→reinsert, duplicate
    /// insert, changed source, changed timestamp, changed entities, repeated mutation, and erasure.
    #[test]
    fn r2_06_posting_mutation_context_handles_all_transitions_without_orphans() {
        let engine = MemoryEngine::new();
        let s = scope(0xE1);
        let k1 = KOID(1u128.to_be_bytes());
        let k2 = KOID(2u128.to_be_bytes());

        // Tx1: insert k1, then delete k1 in same tx -> zero persisted keys.
        let mut tx1 = PostingMutationContext::new(1, s);
        tx1.put(&engine, &k1, "slack", 100, &["alpha"]).unwrap();
        assert!(tx1.delete(&engine, &k1).unwrap());
        let mut b1 = WriteBatch::default();
        tx1.finalize(&mut b1);
        engine.write_batch(&b1).unwrap();
        assert!(engine
            .get(&encode_posting_reverse_key(1, &s, &k1))
            .unwrap()
            .is_none());
        assert!(engine
            .scan(&time_source_prefix(
                1,
                &s,
                &derive_source_token(&s, "slack")
            ))
            .unwrap()
            .is_empty());

        // Tx2: insert k2 initially.
        let mut tx2 = PostingMutationContext::new(1, s);
        tx2.put(&engine, &k2, "slack", 100, &["alpha", "beta"])
            .unwrap();
        let mut b2 = WriteBatch::default();
        tx2.finalize(&mut b2);
        engine.write_batch(&b2).unwrap();

        // Tx3: delete→reinsert, duplicate put, change source/ts/entities repeatedly in one tx.
        let mut tx3 = PostingMutationContext::new(1, s);
        assert!(tx3.delete(&engine, &k2).unwrap());
        tx3.put(&engine, &k2, "email", 200, &["gamma"]).unwrap();
        tx3.put(&engine, &k2, "notes", 300, &["delta"]).unwrap();
        tx3.put(&engine, &k2, "notes", 300, &["delta"]).unwrap(); // duplicate
        let mut b3 = WriteBatch::default();
        tx3.finalize(&mut b3);
        engine.write_batch(&b3).unwrap();

        // Old source/entity postings must be completely gone (no orphans).
        assert!(engine
            .scan(&time_source_prefix(
                1,
                &s,
                &derive_source_token(&s, "slack")
            ))
            .unwrap()
            .is_empty());
        assert!(engine
            .scan(&time_source_prefix(
                1,
                &s,
                &derive_source_token(&s, "email")
            ))
            .unwrap()
            .is_empty());
        for old_ent in ["alpha", "beta", "gamma"] {
            assert!(engine
                .scan(&entity_posting_prefix(
                    1,
                    &s,
                    &derive_entity_token(&s, old_ent)
                ))
                .unwrap()
                .is_empty());
        }
        // Only final posting (notes, 300, delta) exists.
        assert_eq!(
            engine
                .scan(&time_source_prefix(
                    1,
                    &s,
                    &derive_source_token(&s, "notes")
                ))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            engine
                .scan(&entity_posting_prefix(
                    1,
                    &s,
                    &derive_entity_token(&s, "delta")
                ))
                .unwrap()
                .len(),
            1
        );

        // Tx4: erasure removes everything cleanly.
        let mut tx4 = PostingMutationContext::new(1, s);
        assert!(tx4.delete(&engine, &k2).unwrap());
        let mut b4 = WriteBatch::default();
        tx4.finalize(&mut b4);
        engine.write_batch(&b4).unwrap();
        assert!(engine
            .get(&encode_posting_reverse_key(1, &s, &k2))
            .unwrap()
            .is_none());
        assert!(engine
            .scan(&entity_posting_prefix(
                1,
                &s,
                &derive_entity_token(&s, "delta")
            ))
            .unwrap()
            .is_empty());
    }

    /// R2-07 & R3-03: Round-robin entity scanning prevents a hot entity from starving a rare
    /// entity under a tight budget, and separates fetched/evaluated/eligible/returned counters.
    #[test]
    fn r2_07_r3_03_round_robin_prevents_hot_entity_starvation_and_separates_counters() {
        let engine = MemoryEngine::new();
        let alice = scope(0xF1);
        let mut b = WriteBatch::default();
        // 200 entries on hot entity "common" from same source "slack" (excluded).
        for i in 1u64..=200 {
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
        // 1 entry on rare entity "rare-gem" from cross-source "email" (eligible).
        let k_rare = KOID(9001u128.to_be_bytes());
        stage_posting_put(&mut b, 1, &alice, "email", 500, &k_rare, &["rare-gem"]);
        engine.write_batch(&b).unwrap();

        let et_common = derive_entity_token(&alice, "common");
        let et_rare = derive_entity_token(&alice, "rare-gem");
        let src_slack = derive_source_token(&alice, "slack");

        let res = shared_entity_neighbors(
            &engine,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &KOID(9999u128.to_be_bytes()),
                anchor_observed_ms: 500,
                entity_tokens: &[et_common, et_rare],
                from_ms: None,
                before_ms: None,
                exclude_source: Some(&src_slack),
                exclude_koids: &BTreeSet::new(),
                distinct_sources: true,
                candidate_budget: 20,
                limit: 5,
            },
        )
        .unwrap();

        assert_eq!(res.neighbors, vec![(k_rare, 1)]);
        assert!(res.budget_exhausted);
        assert_eq!(res.returned_rows, 1);
        assert_eq!(res.eligible_rows, 1);
        assert_eq!(res.evaluated_rows, 20);
        assert!(res.fetched_rows >= res.evaluated_rows);
    }

    /// R4-01: Adaptive quantum under tight budget (`candidate_budget = 2`, 2 entities) visits
    /// BOTH entities instead of letting entity 0 burn the entire budget. Also runs deterministic
    /// generated equivalence cases against the real `TemporalGraph::entity_links` oracle.
    #[test]
    fn r4_01_adaptive_quantum_and_generated_temporal_graph_oracle() {
        // 1. Tight-budget fairness: hot entity (10 rows, same source) + rare entity (1 row, cross source).
        let engine = MemoryEngine::new();
        let alice = scope(0xF9);
        let mut tx = PostingMutationContext::new(1, alice);
        for i in 1u64..=10 {
            tx.put(
                &engine,
                &KOID((i as u128).to_be_bytes()),
                "slack",
                i * 10,
                &["hot-ent"],
            )
            .unwrap();
        }
        let k_rare = KOID(777u128.to_be_bytes());
        tx.put(&engine, &k_rare, "email", 50, &["rare-ent"])
            .unwrap();
        let mut b = WriteBatch::default();
        tx.finalize(&mut b);
        engine.write_batch(&b).unwrap();

        let res = shared_entity_neighbors(
            &engine,
            &SharedEntityQuery {
                generation: 1,
                scope: &alice,
                anchor_koid: &KOID(9999u128.to_be_bytes()),
                anchor_observed_ms: 50,
                entity_tokens: &[
                    derive_entity_token(&alice, "hot-ent"),
                    derive_entity_token(&alice, "rare-ent"),
                ],
                from_ms: None,
                before_ms: None,
                exclude_source: Some(&derive_source_token(&alice, "slack")),
                exclude_koids: &BTreeSet::new(),
                distinct_sources: true,
                candidate_budget: 2, // ONLY 2 rows total across 2 entities -> quantum MUST be 1!
                limit: 5,
            },
        )
        .unwrap();
        assert_eq!(res.neighbors, vec![(k_rare, 1)]);
        assert_eq!(res.evaluated_rows, 2);

        // 2. Seeded deterministic generated differential cases vs real TemporalGraph oracle.
        let mut seed: u64 = 0x5EED_CAFE_2026_0401;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let srcs = ["slack", "email", "notes", "jira"];
        let ents = ["ent-a", "ent-b", "ent-c", "ent-d"];
        for case in 0..10u128 {
            let eng = MemoryEngine::new();
            let owner = scope(0x30 + case as u8);
            let mut mctx = PostingMutationContext::new(1, owner);
            let mut objects = Vec::new();
            let anchor_id = case * 100 + 1;
            let anchor_ents = vec!["ent-a", "ent-b", "ent-c"];
            mctx.put(
                &eng,
                &KOID(anchor_id.to_be_bytes()),
                "slack",
                500,
                &anchor_ents,
            )
            .unwrap();
            objects.push(make_mem_ko(anchor_id, "slack", 500, &anchor_ents));

            for j in 2..=18u128 {
                let id = case * 100 + j;
                let src = srcs[next() % srcs.len()];
                let ts = 100 + (next() % 900) as u64;
                let mut picked = Vec::new();
                for e in ents {
                    if next().is_multiple_of(2) {
                        picked.push(e);
                    }
                }
                if picked.is_empty() {
                    picked.push(ents[next() % ents.len()]);
                }
                mctx.put(&eng, &KOID(id.to_be_bytes()), src, ts, &picked)
                    .unwrap();
                objects.push(make_mem_ko(id, src, ts, &picked));
            }
            let mut batch = WriteBatch::default();
            mctx.finalize(&mut batch);
            eng.write_batch(&batch).unwrap();

            let q = super::super::context::MemoryContextQuery {
                anchor_koid: KOID(anchor_id.to_be_bytes()).to_hex(),
                max_hops: 1,
                max_nodes: 10,
                entity_branches: 3,
                observed_from_ms: Some(100),
                observed_before_ms: Some(1_000),
            };
            let oracle = super::super::context::oracle_entity_links_for_test(
                objects,
                &q,
                KOID(anchor_id.to_be_bytes()),
                3,
            )
            .unwrap();
            let got: Vec<KOID> = shared_entity_neighbors(
                &eng,
                &SharedEntityQuery {
                    generation: 1,
                    scope: &owner,
                    anchor_koid: &KOID(anchor_id.to_be_bytes()),
                    anchor_observed_ms: 500,
                    entity_tokens: &[
                        derive_entity_token(&owner, "ent-a"),
                        derive_entity_token(&owner, "ent-b"),
                        derive_entity_token(&owner, "ent-c"),
                    ],
                    from_ms: Some(100),
                    before_ms: Some(1_000),
                    exclude_source: Some(&derive_source_token(&owner, "slack")),
                    exclude_koids: &BTreeSet::new(),
                    distinct_sources: true,
                    candidate_budget: 1_000,
                    limit: 3,
                },
            )
            .unwrap()
            .neighbors
            .into_iter()
            .map(|(k, _)| k)
            .collect();
            assert_eq!(got, oracle, "generated oracle mismatch in case {case}");
        }
    }
}
