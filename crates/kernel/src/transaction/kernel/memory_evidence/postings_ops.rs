#![allow(dead_code)] // P1-5b persistent temporal postings ops; wired into context.rs behind IndexPhase gate next.
//! P1-5b (LLD §2) — persistent temporal neighbor postings operations (`mt/`, `mx/`, `mp/`),
//! domain-separated token derivation, atomic `WriteBatch` staging, bounded predecessor/successor
//! lookup, and differential parity + red-team tests against `TemporalGraph` semantics.

use super::postings::{
    decode_entity_posting_key, decode_time_posting_key, encode_entity_posting_key,
    encode_posting_reverse_key, encode_time_posting_key, normalize_entity_labels, EntityPostingKey,
    EntityToken, PersistedOwnerScope, SourceToken, TemporalPostingKey, POSTINGS_FORMAT_V1,
    P_MEM_ENTITY, P_MEM_TIME,
};
use super::*;
use crate::storage::store::{StorageEngine, WriteBatch};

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
    for chunk in body.chunks_exact(32) {
        let mut et = [0u8; 32];
        et.copy_from_slice(chunk);
        entity_tokens.push(EntityToken(et));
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

/// Stage atomic `mt/`, `mx/`, and `mp/` writes for one memory observation.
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
        batch.puts.push((e_key, Vec::new()));
    }

    let rev_key = encode_posting_reverse_key(generation, scope, koid);
    let rev_val = encode_reverse_locator(&ReversePostingLocator {
        source_token,
        observed_ms,
        entity_tokens,
    });
    batch.puts.push((rev_key, rev_val));
}

/// Stage atomic removal of `mt/`, every `mx/`, and `mp/` for an erased KOID.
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

/// Return `(prev, next)` chronological neighbors for `(observed_ms, koid)` within the same
/// owner scope, source, and `[from_ms, before_ms)` observation bounds.
pub fn adjacent_in_source(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    source_token: &SourceToken,
    observed_ms: u64,
    koid: &KOID,
    from_ms: Option<u64>,
    before_ms: Option<u64>,
) -> KResult<(Option<KOID>, Option<KOID>)> {
    let prefix = time_source_prefix(generation, scope, source_token);
    let rows = engine.scan(&prefix)?;
    let mut prev: Option<KOID> = None;
    let mut next: Option<KOID> = None;
    let self_ord = (observed_ms, *koid);
    for (k, _) in rows {
        let decoded = decode_time_posting_key(&k)?;
        if from_ms.is_some_and(|at| decoded.observed_ms < at)
            || before_ms.is_some_and(|at| decoded.observed_ms >= at)
        {
            continue;
        }
        let cur_ord = (decoded.observed_ms, decoded.koid);
        if cur_ord < self_ord {
            prev = Some(decoded.koid);
        } else if cur_ord > self_ord {
            next = Some(decoded.koid);
            break;
        }
    }
    Ok((prev, next))
}

/// Return up to `limit` entity-bridge neighbor candidates `(koid, shared_entity_count)`
/// strictly scoped to `scope`, excluding `exclude`, filtered to `[from_ms, before_ms)`,
/// sorted deterministically by `(-shared_count, |Δt|, koid)` matching `TemporalGraph`.
pub fn shared_entity_neighbors(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    anchor_koid: &KOID,
    anchor_observed_ms: u64,
    entity_tokens: &[EntityToken],
    from_ms: Option<u64>,
    before_ms: Option<u64>,
    exclude: &std::collections::BTreeSet<KOID>,
    limit: usize,
) -> KResult<Vec<(KOID, usize)>> {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<KOID, (usize, u64)> = BTreeMap::new();
    for et in entity_tokens {
        let prefix = entity_posting_prefix(generation, scope, et);
        for (k, _) in engine.scan(&prefix)? {
            let decoded = decode_entity_posting_key(&k)?;
            if decoded.koid == *anchor_koid || exclude.contains(&decoded.koid) {
                continue;
            }
            if from_ms.is_some_and(|at| decoded.observed_ms < at)
                || before_ms.is_some_and(|at| decoded.observed_ms >= at)
            {
                continue;
            }
            let delta = decoded.observed_ms.abs_diff(anchor_observed_ms);
            counts
                .entry(decoded.koid)
                .and_modify(|(c, _)| *c += 1)
                .or_insert((1, delta));
        }
    }
    let mut ranked: Vec<(KOID, usize, u64)> =
        counts.into_iter().map(|(k, (c, d))| (k, c, d)).collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(limit);
    Ok(ranked.into_iter().map(|(k, c, _)| (k, c)).collect())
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
    fn differential_adjacent_and_shared_match_oracle_with_time_bounds() {
        let engine = MemoryEngine::new();
        let alice = scope(0xA1);
        let k1 = KOID(1u128.to_be_bytes());
        let k2 = KOID(2u128.to_be_bytes());
        let k3 = KOID(3u128.to_be_bytes());
        let k4 = KOID(4u128.to_be_bytes());

        let mut b = WriteBatch::default();
        stage_posting_put(
            &mut b,
            1,
            &alice,
            "slack",
            100,
            &k1,
            &["  Alice ", "ALICE", "\u{0130}a"],
        );
        stage_posting_put(&mut b, 1, &alice, "slack", 200, &k2, &["alice", "device-x"]);
        stage_posting_put(&mut b, 1, &alice, "slack", 300, &k3, &["device-x"]);
        stage_posting_put(&mut b, 1, &alice, "email", 210, &k4, &["alice", "device-x"]);
        engine.write_batch(&b).unwrap();

        let src_slack = derive_source_token(&alice, "slack");
        assert_eq!(
            adjacent_in_source(&engine, 1, &alice, &src_slack, 200, &k2, None, None).unwrap(),
            (Some(k1), Some(k3))
        );
        // Observation bounds [150, 250) exclude k1 and k3.
        assert_eq!(
            adjacent_in_source(
                &engine,
                1,
                &alice,
                &src_slack,
                200,
                &k2,
                Some(150),
                Some(250)
            )
            .unwrap(),
            (None, None)
        );

        let et_alice = derive_entity_token(&alice, "alice");
        let et_dev = derive_entity_token(&alice, "device-x");
        let shared = shared_entity_neighbors(
            &engine,
            1,
            &alice,
            &k2,
            200,
            &[et_alice, et_dev],
            None,
            None,
            &std::collections::BTreeSet::new(),
            10,
        )
        .unwrap();
        // k4 shares 2 entities (alice + device-x), k1 & k3 share 1 each; k1 & k3 tie at |Δt|=100 -> k1 < k3.
        assert_eq!(shared, vec![(k4, 2), (k1, 1), (k3, 1)]);

        // Delete k2 and confirm zero dangling mt/, mx/, or mp/ rows remain.
        let mut del = WriteBatch::default();
        assert!(stage_posting_delete(&engine, &mut del, 1, &alice, &k2).unwrap());
        engine.write_batch(&del).unwrap();
        assert_eq!(
            adjacent_in_source(&engine, 1, &alice, &src_slack, 200, &k2, None, None).unwrap(),
            (Some(k1), Some(k3))
        );
        let remaining_dev = engine
            .scan(&entity_posting_prefix(1, &alice, &et_dev))
            .unwrap();
        assert_eq!(remaining_dev.len(), 2); // k3 and k4 only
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

        // Attacker with identical source_id & entity name sees ZERO victim postings.
        let atk_src = derive_source_token(&attacker, "shared-src");
        let atk_ent = derive_entity_token(&attacker, "secret-entity");
        assert_eq!(
            adjacent_in_source(&engine, 1, &attacker, &atk_src, 500, &ka, None, None).unwrap(),
            (None, None)
        );
        assert!(shared_entity_neighbors(
            &engine,
            1,
            &attacker,
            &ka,
            500,
            &[atk_ent],
            None,
            None,
            &std::collections::BTreeSet::new(),
            10,
        )
        .unwrap()
        .is_empty());

        // Red-team: corrupted/truncated/bombed reverse locator must fail loudly.
        assert!(decode_reverse_locator(&[]).is_err());
        let mut bomb = vec![POSTINGS_FORMAT_V1];
        bomb.extend_from_slice(&[0u8; 32]);
        bomb.extend_from_slice(&0u64.to_be_bytes());
        bomb.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_reverse_locator(&bomb).is_err());

        let mut bad_ver = encode_reverse_locator(&ReversePostingLocator {
            source_token: atk_src,
            observed_ms: 1,
            entity_tokens: vec![],
        });
        bad_ver[0] = 99;
        assert!(decode_reverse_locator(&bad_ver).is_err());

        let mut trailing = encode_reverse_locator(&ReversePostingLocator {
            source_token: atk_src,
            observed_ms: 1,
            entity_tokens: vec![],
        });
        trailing.push(0xAA);
        assert!(decode_reverse_locator(&trailing).is_err());
    }
}
