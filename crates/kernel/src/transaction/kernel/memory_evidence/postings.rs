#![allow(dead_code)] // P1-5a phase-a foundation codec; wired into context.rs in P1-5b.
//! P1-5a (LLD §2) — temporal neighbor postings codec & `NeighborReader` interface.
//!
//! Uses distinct, collision-checked key family prefixes (`mt/`, `mx/`, `mp/`),
//! format byte `1`, big-endian fixed integers (`observed_ms` BE64 so lexicographic
//! order matches chronological order), length-delimited tokens, and fixed 16-byte
//! canonical KOIDs. Decoders strictly reject trailing bytes and unknown versions.
//! Existing `TemporalGraph` remains the correctness oracle.

use super::*;

pub const POSTINGS_FORMAT_V1: u8 = 1;
pub const P_MEM_TIME: &[u8] = b"mt/";
pub const P_MEM_ENTITY: &[u8] = b"mx/";
pub const P_MEM_POSTING_REV: &[u8] = b"mp/";

/// Existing entity normalization rule: trim, minimum 3 chars, lowercase, deduplicate.
pub fn normalize_entity_labels<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for s in raw {
        let norm = s.trim().to_lowercase();
        if norm.chars().count() >= 3 {
            out.push(norm);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Encode an `mt/` chronological posting key:
/// `mt/ | fmt | gen BE64 | source_token len+bytes | observed_ms BE64 | KOID(16)`.
pub fn encode_time_posting_key(
    generation: u64,
    source_token: &[u8],
    observed_ms: u64,
    koid: &KOID,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_TIME.len() + 1 + 8 + 4 + source_token.len() + 8 + 16);
    out.extend_from_slice(P_MEM_TIME);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&(source_token.len() as u32).to_be_bytes());
    out.extend_from_slice(source_token);
    out.extend_from_slice(&observed_ms.to_be_bytes());
    out.extend_from_slice(koid.as_bytes());
    out
}

/// Strictly decode an `mt/` chronological posting key.
pub fn decode_time_posting_key(raw: &[u8]) -> KResult<(u64, Vec<u8>, u64, KOID)> {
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
    if buf.len() < 12 {
        return Err(KError::Codec("truncated time posting header".into()));
    }
    let mut g = [0u8; 8];
    g.copy_from_slice(&buf[..8]);
    let generation = u64::from_be_bytes(g);
    let tok_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    buf = &buf[12..];
    if buf.len() != tok_len + 8 + 16 {
        return Err(KError::Codec(
            "invalid length or trailing bytes in time posting key".into(),
        ));
    }
    let source_token = buf[..tok_len].to_vec();
    buf = &buf[tok_len..];
    let mut ts = [0u8; 8];
    ts.copy_from_slice(&buf[..8]);
    let observed_ms = u64::from_be_bytes(ts);
    buf = &buf[8..];
    let mut k = [0u8; 16];
    k.copy_from_slice(&buf[..16]);
    Ok((generation, source_token, observed_ms, KOID(k)))
}

/// Encode an `mx/` entity-bridge posting key:
/// `mx/ | fmt | gen BE64 | entity_token len+bytes | observed_ms BE64 | KOID(16)`.
pub fn encode_entity_posting_key(
    generation: u64,
    entity_token: &[u8],
    observed_ms: u64,
    koid: &KOID,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_ENTITY.len() + 1 + 8 + 4 + entity_token.len() + 8 + 16);
    out.extend_from_slice(P_MEM_ENTITY);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&(entity_token.len() as u32).to_be_bytes());
    out.extend_from_slice(entity_token);
    out.extend_from_slice(&observed_ms.to_be_bytes());
    out.extend_from_slice(koid.as_bytes());
    out
}

/// Encode an `mp/` reverse posting locator key for erasure cleanup.
pub fn encode_posting_reverse_key(generation: u64, koid: &KOID) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_POSTING_REV.len() + 1 + 8 + 16);
    out.extend_from_slice(P_MEM_POSTING_REV);
    out.push(POSTINGS_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(koid.as_bytes());
    out
}

/// Reader interface decoupling temporal BFS traversal (`context.rs`) from
/// whether neighbors come from the full-graph oracle or persistent postings.
pub(super) trait NeighborReader {
    fn anchor(&mut self, koid: &KOID) -> KResult<Option<KnowledgeObject>>;
    fn adjacent(&mut self, node: &KOID) -> KResult<(Option<KOID>, Option<KOID>)>;
    fn shared(&mut self, node: &KOID, limit: usize) -> KResult<Vec<(KOID, usize)>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_posting_orders_chronologically_and_rejects_trailing_bytes() {
        let src = b"src_tok_a";
        let k1 = KOID(1u128.to_be_bytes());
        let k2 = KOID(2u128.to_be_bytes());
        let early = encode_time_posting_key(1, src, 100, &k2);
        let late = encode_time_posting_key(1, src, 200, &k1);
        assert!(early < late, "BE64 timestamp must order lexicographically");
        assert_eq!(
            decode_time_posting_key(&early).unwrap(),
            (1, src.to_vec(), 100, k2)
        );
        let mut bad = early.clone();
        bad.push(0);
        assert!(decode_time_posting_key(&bad).is_err());

        let mut bad_ver = early;
        bad_ver[P_MEM_TIME.len()] = 7;
        assert!(decode_time_posting_key(&bad_ver).is_err());
    }

    #[test]
    fn entity_normalization_trims_lowercases_dedups_and_drops_short() {
        let got = normalize_entity_labels(["  Alice ", "ALICE", "ab", "  bob  ", ""]);
        assert_eq!(got, vec!["alice".to_string(), "bob".to_string()]);
    }
}
