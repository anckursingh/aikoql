#![allow(dead_code)] // P1-6b isolated delta codec foundation; write activation gated on dual-reader rollout.
//! P1-6b (RFC #117 / LLD §3) — frozen binary delta envelope for incremental event-history storage.
//!
//! Layout (all multi-byte integers big-endian):
//! - `[0..4]`  : magic discriminator `b"EH2\0"`
//! - `[4]`     : format version `1`
//! - `[5..13]` : `base_watermark` (u64 BE) — expected length of preceding base `event_refs`
//! - `[13..21]`: `total_event_count` (u64 BE) — total logical event count after applying delta
//! - `[21..25]`: `delta_count` (u32 BE) — number of appended `EventRef` records in this delta
//! - `[25..]`  : `delta_count * 17` bytes, each `seq BE64 | kind u8 | commit_ts BE64`
//!
//! Strictly enforces allocation caps before allocating, rejects unknown magic/format/kind tags,
//! rejects trailing bytes, and validates watermark continuity during reconstruction.

use crate::knowledge::kom::{EventKind, EventRef};
use crate::{KError, KResult};

pub const EVENT_HISTORY_V2_MAGIC: &[u8; 4] = b"EH2\0";
pub const EVENT_HISTORY_V2_FORMAT: u8 = 1;
pub const EVENT_HISTORY_V2_HEADER_LEN: usize = 4 + 1 + 8 + 8 + 4; // 25 bytes
pub const EVENT_REF_WIRE_LEN: usize = 8 + 1 + 8; // 17 bytes
pub const MAX_EVENT_REFS_PER_DELTA: usize = 100_000;
pub const MAX_EVENT_HISTORY_V2_BODY: usize =
    EVENT_HISTORY_V2_HEADER_LEN + MAX_EVENT_REFS_PER_DELTA * EVENT_REF_WIRE_LEN;

/// Frozen V2 incremental event-history delta envelope.
#[derive(Clone, Debug, PartialEq)]
pub struct EventHistoryDeltaV2 {
    pub base_watermark: u64,
    pub total_event_count: u64,
    pub delta_refs: Vec<EventRef>,
}

fn event_kind_from_tag(tag: u8) -> KResult<EventKind> {
    match tag {
        0 => Ok(EventKind::Created),
        1 => Ok(EventKind::Updated),
        2 => Ok(EventKind::Forgotten),
        3 => Ok(EventKind::LifecycleChanged),
        4 => Ok(EventKind::ClaimAsserted),
        5 => Ok(EventKind::Audit),
        6 => Ok(EventKind::EpistemicChanged),
        other => Err(KError::Codec(format!(
            "unknown EventKind tag {other} in event history v2"
        ))),
    }
}

/// Encode an `EventHistoryDeltaV2` into its frozen canonical byte representation.
pub fn encode_event_history_v2(delta: &EventHistoryDeltaV2) -> KResult<Vec<u8>> {
    if delta.delta_refs.len() > MAX_EVENT_REFS_PER_DELTA {
        return Err(KError::Codec(format!(
            "event history v2 delta count {} exceeds max {}",
            delta.delta_refs.len(),
            MAX_EVENT_REFS_PER_DELTA
        )));
    }
    let expected_total = delta
        .base_watermark
        .checked_add(delta.delta_refs.len() as u64)
        .ok_or_else(|| KError::Codec("event history v2 total count overflow".into()))?;
    if delta.total_event_count != expected_total {
        return Err(KError::Codec(format!(
            "event history v2 total_event_count {} != base_watermark {} + delta {}",
            delta.total_event_count,
            delta.base_watermark,
            delta.delta_refs.len()
        )));
    }

    let mut out = Vec::with_capacity(
        EVENT_HISTORY_V2_HEADER_LEN + delta.delta_refs.len() * EVENT_REF_WIRE_LEN,
    );
    out.extend_from_slice(EVENT_HISTORY_V2_MAGIC);
    out.push(EVENT_HISTORY_V2_FORMAT);
    out.extend_from_slice(&delta.base_watermark.to_be_bytes());
    out.extend_from_slice(&delta.total_event_count.to_be_bytes());
    out.extend_from_slice(&(delta.delta_refs.len() as u32).to_be_bytes());
    for r in &delta.delta_refs {
        out.extend_from_slice(&r.seq.to_be_bytes());
        out.push(r.kind.tag());
        out.extend_from_slice(&r.commit_ts.to_be_bytes());
    }
    Ok(out)
}

/// Strictly decode an `EventHistoryDeltaV2`, enforcing bounds before allocation.
pub fn decode_event_history_v2(raw: &[u8]) -> KResult<EventHistoryDeltaV2> {
    if raw.len() < EVENT_HISTORY_V2_HEADER_LEN {
        return Err(KError::Codec("truncated event history v2 header".into()));
    }
    if raw.len() > MAX_EVENT_HISTORY_V2_BODY {
        return Err(KError::Codec(format!(
            "event history v2 body {} exceeds max {}",
            raw.len(),
            MAX_EVENT_HISTORY_V2_BODY
        )));
    }
    if &raw[0..4] != EVENT_HISTORY_V2_MAGIC {
        return Err(KError::Codec("event history v2 magic mismatch".into()));
    }
    let fmt = raw[4];
    if fmt != EVENT_HISTORY_V2_FORMAT {
        return Err(KError::Codec(format!(
            "unsupported event history v2 format version {fmt}"
        )));
    }
    let base_watermark = u64::from_be_bytes(raw[5..13].try_into().unwrap());
    let total_event_count = u64::from_be_bytes(raw[13..21].try_into().unwrap());
    let delta_count = u32::from_be_bytes(raw[21..25].try_into().unwrap()) as usize;
    if delta_count > MAX_EVENT_REFS_PER_DELTA {
        return Err(KError::Codec(format!(
            "event history v2 delta count {delta_count} exceeds cap"
        )));
    }
    let expected_total = base_watermark
        .checked_add(delta_count as u64)
        .ok_or_else(|| KError::Codec("event history v2 total count overflow".into()))?;
    if total_event_count != expected_total {
        return Err(KError::Codec(
            "event history v2 watermark/total count mismatch".into(),
        ));
    }
    let body = &raw[EVENT_HISTORY_V2_HEADER_LEN..];
    let expected_body_len = delta_count
        .checked_mul(EVENT_REF_WIRE_LEN)
        .ok_or_else(|| KError::Codec("event history v2 body length overflow".into()))?;
    if body.len() != expected_body_len {
        return Err(KError::Codec(
            "invalid length or trailing bytes in event history v2".into(),
        ));
    }

    let mut delta_refs = Vec::with_capacity(delta_count);
    for chunk in body.as_chunks::<EVENT_REF_WIRE_LEN>().0 {
        let seq = u64::from_be_bytes(chunk[0..8].try_into().unwrap());
        let kind = event_kind_from_tag(chunk[8])?;
        let commit_ts = u64::from_be_bytes(chunk[9..17].try_into().unwrap());
        delta_refs.push(EventRef {
            seq,
            kind,
            commit_ts,
        });
    }
    Ok(EventHistoryDeltaV2 {
        base_watermark,
        total_event_count,
        delta_refs,
    })
}

/// Dual-reader reconstruction verifying watermark continuity before returning canonical V1 refs.
pub fn reconstruct_event_refs(
    base_refs: &[EventRef],
    delta: &EventHistoryDeltaV2,
) -> KResult<Vec<EventRef>> {
    if base_refs.len() as u64 != delta.base_watermark {
        return Err(KError::Codec(format!(
            "event history v2 base watermark {} != provided base len {}",
            delta.base_watermark,
            base_refs.len()
        )));
    }
    let mut out = Vec::with_capacity(base_refs.len() + delta.delta_refs.len());
    out.extend_from_slice(base_refs);
    out.extend_from_slice(&delta.delta_refs);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_fixture_and_empty_history_roundtrip() {
        let empty = EventHistoryDeltaV2 {
            base_watermark: 0,
            total_event_count: 0,
            delta_refs: vec![],
        };
        let enc_empty = encode_event_history_v2(&empty).unwrap();
        assert_eq!(enc_empty.len(), EVENT_HISTORY_V2_HEADER_LEN);
        assert_eq!(&enc_empty[0..4], b"EH2\0");
        assert_eq!(enc_empty[4], 1);
        assert_eq!(decode_event_history_v2(&enc_empty).unwrap(), empty);

        let one = EventHistoryDeltaV2 {
            base_watermark: 10,
            total_event_count: 11,
            delta_refs: vec![EventRef {
                seq: 42,
                kind: EventKind::Updated,
                commit_ts: 1_700_000_000,
            }],
        };
        let enc = encode_event_history_v2(&one).unwrap();
        assert_eq!(enc.len(), EVENT_HISTORY_V2_HEADER_LEN + EVENT_REF_WIRE_LEN);
        assert_eq!(decode_event_history_v2(&enc).unwrap(), one);
    }

    #[test]
    fn reconstruct_matches_v1_and_rejects_watermark_mismatch() {
        let base = vec![
            EventRef {
                seq: 1,
                kind: EventKind::Created,
                commit_ts: 100,
            },
            EventRef {
                seq: 2,
                kind: EventKind::Updated,
                commit_ts: 200,
            },
        ];
        let delta = EventHistoryDeltaV2 {
            base_watermark: 2,
            total_event_count: 3,
            delta_refs: vec![EventRef {
                seq: 3,
                kind: EventKind::Updated,
                commit_ts: 300,
            }],
        };
        let full = reconstruct_event_refs(&base, &delta).unwrap();
        assert_eq!(full.len(), 3);
        assert_eq!(full[2].seq, 3);

        // Missing base record must fail loudly.
        assert!(reconstruct_event_refs(&base[..1], &delta).is_err());
    }

    #[test]
    fn red_team_rejects_oom_bomb_bad_magic_bad_version_trailing_and_bad_kind() {
        // Length-prefix bomb (u32::MAX delta_count) must fail before allocating.
        let mut bomb = Vec::new();
        bomb.extend_from_slice(EVENT_HISTORY_V2_MAGIC);
        bomb.push(EVENT_HISTORY_V2_FORMAT);
        bomb.extend_from_slice(&0u64.to_be_bytes());
        bomb.extend_from_slice(&(u32::MAX as u64).to_be_bytes());
        bomb.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_event_history_v2(&bomb).is_err());

        // Wrong magic & unknown format version.
        let valid = encode_event_history_v2(&EventHistoryDeltaV2 {
            base_watermark: 0,
            total_event_count: 1,
            delta_refs: vec![EventRef {
                seq: 1,
                kind: EventKind::Created,
                commit_ts: 10,
            }],
        })
        .unwrap();

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(decode_event_history_v2(&bad_magic).is_err());

        let mut bad_ver = valid.clone();
        bad_ver[4] = 9;
        assert!(decode_event_history_v2(&bad_ver).is_err());

        let mut bad_kind = valid.clone();
        bad_kind[EVENT_HISTORY_V2_HEADER_LEN + 8] = 250;
        assert!(decode_event_history_v2(&bad_kind).is_err());

        let mut trailing = valid.clone();
        trailing.push(0xFF);
        assert!(decode_event_history_v2(&trailing).is_err());

        // Truncated header.
        assert!(decode_event_history_v2(&valid[..10]).is_err());
    }
}
