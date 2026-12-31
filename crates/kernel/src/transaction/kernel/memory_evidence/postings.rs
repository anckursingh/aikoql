#![allow(dead_code)] // P1-5a phase-a foundation codec; wired into context.rs in P1-5b.
//! P1-5a (LLD §2) — temporal neighbor postings codec & `NeighborReader` interface.
//!
//! Uses distinct, collision-checked key family prefixes (`mt/`, `mte/`, `mp/`),
//! format byte `1`, big-endian fixed integers (`observed_ms` BE64 so lexicographic
//! order matches chronological order), length-delimited tokens, and fixed 16-byte
//! canonical KOIDs. Decoders strictly reject trailing bytes and unknown versions.
//! Existing `TemporalGraph` remains the correctness oracle.

use super::*;

pub const POSTINGS_FORMAT_V1: u8 = 1;
pub const P_MEM_TIME: &[u8] = b"mt/";
pub const P_MEM_ENTITY: &[u8] = b"mte/";
pub const P_MEM_POSTING_REV: &[u8] = b"mp/";
pub(super) const POSTING_PREFIXES: [&[u8]; 3] = [P_MEM_TIME, P_MEM_ENTITY, P_MEM_POSTING_REV];

pub(super) fn posting_scope_prefix(
    family: &[u8],
    generation: u64,
    scope: &PersistedOwnerScope,
) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(family.len() + 1 + 8 + 4 + 32);
    prefix.extend_from_slice(family);
    prefix.push(POSTINGS_FORMAT_V1);
    prefix.extend_from_slice(&generation.to_be_bytes());
    push_scope(&mut prefix, scope);
    prefix
}

pub use super::scope::PersistedOwnerScope;

/// Domain-separated fixed-size source token derived from `(PersistedOwnerScope, source_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceToken(pub [u8; 32]);

/// Domain-separated fixed-size entity token derived from `(PersistedOwnerScope, normalized_entity)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntityToken(pub [u8; 32]);

/// Strongly typed chronological posting key (`mt/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemporalPostingKey {
    pub generation: u64,
    pub scope: PersistedOwnerScope,
    pub source_token: SourceToken,
    pub observed_ms: u64,
    pub koid: KOID,
}

/// Strongly typed entity-bridge posting key (`mte/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityPostingKey {
    pub generation: u64,
    pub scope: PersistedOwnerScope,
    pub entity_token: EntityToken,
    pub observed_ms: u64,
    pub koid: KOID,
}

/// Existing entity normalization rule (matching `context.rs`):
/// trim, check minimum 3 Unicode scalar values BEFORE lowercasing, then lowercase and deduplicate.
pub fn normalize_entity_labels<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for s in raw {
        let trimmed = s.trim();
        if trimmed.chars().count() >= 3 {
            out.push(trimmed.to_lowercase());
        }
    }
    out.sort();
    out.dedup();
    out
}

fn push_scope(out: &mut Vec<u8>, scope: &PersistedOwnerScope) {
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
}

fn read_scope(buf: &mut &[u8]) -> KResult<PersistedOwnerScope> {
    if buf.len() < 4 + 32 {
        return Err(KError::Codec("truncated persisted owner scope".into()));
    }
    let key_version = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let mut owner_token = [0u8; 32];
    owner_token.copy_from_slice(&buf[4..36]);
    *buf = &buf[36..];
    Ok(PersistedOwnerScope {
        key_version,
        owner_token,
    })
}

fn read_token(buf: &mut &[u8]) -> KResult<[u8; 32]> {
    if buf.len() < 32 {
        return Err(KError::Codec("truncated 32-byte posting token".into()));
    }
    let mut tok = [0u8; 32];
    tok.copy_from_slice(&buf[..32]);
    *buf = &buf[32..];
    Ok(tok)
}

/// Encode an `mt/` chronological posting key:
/// `mt/ | fmt | gen BE64 | key_ver BE32 | owner_token(32) | source_token(32) | observed_ms BE64 | KOID(16)`.
pub fn encode_time_posting_key(key: &TemporalPostingKey) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_TIME.len() + 1 + 8 + 4 + 32 + 32 + 8 + 16);
    out.extend_from_slice(P_MEM_TIME);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&key.generation.to_be_bytes());
    push_scope(&mut out, &key.scope);
    out.extend_from_slice(&key.source_token.0);
    out.extend_from_slice(&key.observed_ms.to_be_bytes());
    out.extend_from_slice(key.koid.as_bytes());
    out
}

/// Strictly decode an `mt/` chronological posting key.
pub fn decode_time_posting_key(raw: &[u8]) -> KResult<TemporalPostingKey> {
    let mut buf = raw
        .strip_prefix(P_MEM_TIME)
        .ok_or_else(|| KError::Codec("time posting prefix mismatch".into()))?;
    if buf.is_empty() {
        return Err(KError::Codec("truncated time posting format byte".into()));
    }
    let fmt = buf[0];
    buf = &buf[1..];
    if fmt != POSTINGS_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported time posting format version {fmt}"
        )));
    }
    if buf.len() != 8 + 4 + 32 + 32 + 8 + 16 {
        return Err(KError::Codec(
            "invalid length or trailing bytes in time posting key".into(),
        ));
    }
    let mut g = [0u8; 8];
    g.copy_from_slice(&buf[..8]);
    let generation = u64::from_be_bytes(g);
    buf = &buf[8..];
    let scope = read_scope(&mut buf)?;
    let source_token = SourceToken(read_token(&mut buf)?);
    let mut ts = [0u8; 8];
    ts.copy_from_slice(&buf[..8]);
    let observed_ms = u64::from_be_bytes(ts);
    buf = &buf[8..];
    let mut k = [0u8; 16];
    k.copy_from_slice(&buf[..16]);
    Ok(TemporalPostingKey {
        generation,
        scope,
        source_token,
        observed_ms,
        koid: KOID(k),
    })
}

/// Encode an `mte/` entity-bridge posting key:
/// `mte/ | fmt | gen BE64 | key_ver BE32 | owner_token(32) | entity_token(32) | observed_ms BE64 | KOID(16)`.
pub fn encode_entity_posting_key(key: &EntityPostingKey) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_ENTITY.len() + 1 + 8 + 4 + 32 + 32 + 8 + 16);
    out.extend_from_slice(P_MEM_ENTITY);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&key.generation.to_be_bytes());
    push_scope(&mut out, &key.scope);
    out.extend_from_slice(&key.entity_token.0);
    out.extend_from_slice(&key.observed_ms.to_be_bytes());
    out.extend_from_slice(key.koid.as_bytes());
    out
}

/// Strictly decode an `mte/` entity-bridge posting key.
pub fn decode_entity_posting_key(raw: &[u8]) -> KResult<EntityPostingKey> {
    let mut buf = raw
        .strip_prefix(P_MEM_ENTITY)
        .ok_or_else(|| KError::Codec("entity posting prefix mismatch".into()))?;
    if buf.is_empty() {
        return Err(KError::Codec("truncated entity posting format byte".into()));
    }
    let fmt = buf[0];
    buf = &buf[1..];
    if fmt != POSTINGS_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported entity posting format version {fmt}"
        )));
    }
    if buf.len() != 8 + 4 + 32 + 32 + 8 + 16 {
        return Err(KError::Codec(
            "invalid length or trailing bytes in entity posting key".into(),
        ));
    }
    let mut g = [0u8; 8];
    g.copy_from_slice(&buf[..8]);
    let generation = u64::from_be_bytes(g);
    buf = &buf[8..];
    let scope = read_scope(&mut buf)?;
    let entity_token = EntityToken(read_token(&mut buf)?);
    let mut ts = [0u8; 8];
    ts.copy_from_slice(&buf[..8]);
    let observed_ms = u64::from_be_bytes(ts);
    buf = &buf[8..];
    let mut k = [0u8; 16];
    k.copy_from_slice(&buf[..16]);
    Ok(EntityPostingKey {
        generation,
        scope,
        entity_token,
        observed_ms,
        koid: KOID(k),
    })
}

/// Encode an `mp/` reverse posting locator key for erasure cleanup.
pub fn encode_posting_reverse_key(
    generation: u64,
    scope: &PersistedOwnerScope,
    koid: &KOID,
) -> Vec<u8> {
    let mut out = posting_scope_prefix(P_MEM_POSTING_REV, generation, scope);
    out.extend_from_slice(koid.as_bytes());
    out
}

pub(super) fn decode_posting_reverse_key(raw: &[u8]) -> KResult<(u64, PersistedOwnerScope, KOID)> {
    let body = raw
        .strip_prefix(P_MEM_POSTING_REV)
        .and_then(|row| row.strip_prefix(&[POSTINGS_FORMAT_V1]))
        .filter(|row| row.len() == 8 + 4 + 32 + 16)
        .ok_or_else(|| KError::Codec("invalid reverse posting key".into()))?;
    let (generation, mut scope_and_koid) = body.split_at(8);
    let scope = read_scope(&mut scope_and_koid)?;
    Ok((
        u64::from_be_bytes(generation.try_into().unwrap()),
        scope,
        KOID(scope_and_koid.try_into().unwrap()),
    ))
}

/// Reader interface decoupling temporal BFS traversal (`context.rs`) from
/// whether neighbors come from the full-graph oracle or persistent postings.
///
/// Behavioral invariants (must match `TemporalGraph` under differential testing):
/// - `anchor`: returns the authorized and masked anchor object at the query snapshot, or `None`.
/// - `adjacent`: returns `(prev, next)` chronological neighbors within the same owner scope,
///   same source, and query observation-time bounds, after authorization checks.
/// - `shared`: returns up to `limit` entity-bridge neighbors `(koid, shared_entity_count)`.
///   Implementations MUST apply authorization, masking, observation-time bounds, visited-node
///   exclusion, source diversity rules, and entity bridge budgets **before** truncating to `limit`,
///   and break ties deterministically by `(|Δt|, KOID)` matching `TemporalGraph`.
pub(super) trait NeighborReader {
    fn anchor(&mut self, koid: &KOID) -> KResult<Option<KnowledgeObject>>;
    fn adjacent(&mut self, node: &KOID) -> KResult<(Option<KOID>, Option<KOID>)>;
    fn shared(&mut self, node: &KOID, limit: usize) -> KResult<Vec<(KOID, usize)>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scope(tag: u8) -> PersistedOwnerScope {
        PersistedOwnerScope {
            key_version: 1,
            owner_token: [tag; 32],
        }
    }

    #[test]
    fn time_posting_orders_chronologically_and_rejects_trailing_bytes() {
        let scope = test_scope(0x11);
        let src = SourceToken([0x22; 32]);
        let k1 = KOID(1u128.to_be_bytes());
        let k2 = KOID(2u128.to_be_bytes());
        let early_key = TemporalPostingKey {
            generation: 1,
            scope,
            source_token: src,
            observed_ms: 100,
            koid: k2,
        };
        let late_key = TemporalPostingKey {
            generation: 1,
            scope,
            source_token: src,
            observed_ms: 200,
            koid: k1,
        };
        let early = encode_time_posting_key(&early_key);
        let late = encode_time_posting_key(&late_key);
        assert!(early < late, "BE64 timestamp must order lexicographically");
        assert_eq!(decode_time_posting_key(&early).unwrap(), early_key);

        let mut bad = early.clone();
        bad.push(0);
        assert!(decode_time_posting_key(&bad).is_err());

        let mut bad_ver = early;
        bad_ver[P_MEM_TIME.len()] = 7;
        assert!(decode_time_posting_key(&bad_ver).is_err());
    }

    #[test]
    fn entity_posting_roundtrips_with_owner_scope_separation() {
        let s1 = test_scope(0xAA);
        let s2 = test_scope(0xBB);
        let ent = EntityToken([0x33; 32]);
        let k = KOID(9u128.to_be_bytes());
        let key1 = EntityPostingKey {
            generation: 2,
            scope: s1,
            entity_token: ent,
            observed_ms: 500,
            koid: k,
        };
        let key2 = EntityPostingKey {
            generation: 2,
            scope: s2,
            entity_token: ent,
            observed_ms: 500,
            koid: k,
        };
        let enc1 = encode_entity_posting_key(&key1);
        let enc2 = encode_entity_posting_key(&key2);
        assert_ne!(
            enc1, enc2,
            "distinct owner scopes must never share a posting key"
        );
        assert_eq!(decode_entity_posting_key(&enc1).unwrap(), key1);
    }

    #[test]
    fn entity_normalization_matches_context_pre_lowercase_unicode_length_rule() {
        // U+0130 ('İ') + 'a' has 2 Unicode chars before lowercasing, but 3 after ('i' + U+0307 + 'a').
        // context.rs checks `label.trim().chars().count() >= 3` before lowercasing, so it must be dropped.
        let got = normalize_entity_labels(["  Alice ", "ALICE", "ab", "  bob  ", "", "\u{0130}a"]);
        assert_eq!(got, vec!["alice".to_string(), "bob".to_string()]);
    }
}
