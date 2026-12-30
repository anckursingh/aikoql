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
//! Addresses PR #121 review findings **P1-08** (bound reconstruction checks KOID, generation,
//! watermark, and expected tail sequence) and **P1-09** (immutable hardcoded golden binary fixture).

use crate::knowledge::kom::{EventKind, EventRef};
use crate::{KError, KResult, KOID};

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

/// Authoritative object binding verified during delta reconstruction (P1-08 / T11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryObjectBinding {
    pub expected_koid: KOID,
    pub actual_koid: KOID,
    pub expected_generation: u64,
    pub actual_generation: u64,
    pub expected_tail_seq: Option<u64>,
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

/// Shared invariant validation used by encode, decode, and bound reconstruction (R2-08).
fn validate_delta_header_invariants(
    base_watermark: u64,
    total_event_count: u64,
    delta_count: usize,
) -> KResult<()> {
    if delta_count > MAX_EVENT_REFS_PER_DELTA {
        return Err(KError::Codec(format!(
            "event history v2 delta count {delta_count} exceeds max {MAX_EVENT_REFS_PER_DELTA}"
        )));
    }
    let expected_total = base_watermark
        .checked_add(delta_count as u64)
        .ok_or_else(|| KError::Codec("event history v2 total count overflow".into()))?;
    if expected_total > MAX_LOGICAL_HISTORY_EVENTS as u64 {
        return Err(KError::Codec(format!(
            "event history v2 logical length {expected_total} exceeds max {MAX_LOGICAL_HISTORY_EVENTS}"
        )));
    }
    if total_event_count != expected_total {
        return Err(KError::Codec(format!(
            "event history v2 total_event_count {total_event_count} != base_watermark {base_watermark} + delta {delta_count}"
        )));
    }
    Ok(())
}

/// Encode an `EventHistoryDeltaV2` into its frozen canonical byte representation.
pub fn encode_event_history_v2(delta: &EventHistoryDeltaV2) -> KResult<Vec<u8>> {
    validate_delta_header_invariants(
        delta.base_watermark,
        delta.total_event_count,
        delta.delta_refs.len(),
    )?;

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
    validate_delta_header_invariants(base_watermark, total_event_count, delta_count)?;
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

/// Dual-reader reconstruction verifying canonical KOID, history generation, delta header
/// invariants (max count, overflow, `total_event_count == base_watermark + delta_refs.len()`),
/// base watermark, and expected tail sequence before returning canonical V1 refs (P1-08 / R2-08).
pub fn reconstruct_event_refs_bound(
    binding: &HistoryObjectBinding,
    base_refs: &[EventRef],
    delta: &EventHistoryDeltaV2,
) -> KResult<Vec<EventRef>> {
    if binding.expected_koid != binding.actual_koid {
        return Err(KError::Codec(
            "event history v2 KOID binding mismatch".into(),
        ));
    }
    if binding.expected_generation != binding.actual_generation {
        return Err(KError::Codec(
            "event history v2 generation binding mismatch".into(),
        ));
    }
    validate_delta_header_invariants(
        delta.base_watermark,
        delta.total_event_count,
        delta.delta_refs.len(),
    )?;
    if base_refs.len() as u64 != delta.base_watermark {
        return Err(KError::Codec(format!(
            "event history v2 base watermark {} != provided base len {}",
            delta.base_watermark,
            base_refs.len()
        )));
    }
    let actual_tail_seq = base_refs.last().map(|r| r.seq);
    if actual_tail_seq != binding.expected_tail_seq {
        return Err(KError::Codec(
            "event history v2 tail sequence mismatch".into(),
        ));
    }
    let total_len = base_refs
        .len()
        .checked_add(delta.delta_refs.len())
        .ok_or_else(|| KError::Codec("event history v2 reconstructed length overflow".into()))?;
    if total_len > MAX_LOGICAL_HISTORY_EVENTS {
        return Err(KError::Codec(format!(
            "event history v2 logical length {total_len} exceeds max {MAX_LOGICAL_HISTORY_EVENTS}"
        )));
    }
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(base_refs);
    out.extend_from_slice(&delta.delta_refs);
    Ok(out)
}

pub const P_EH2_META: &[u8] = b"hm/";
pub const P_EH2_DELTA: &[u8] = b"hd/";
const EH2_META_WIRE_LEN: usize = 1 + 16 + 8 + 1 + 8; // version(1) + koid(16) + gen(8) + has_tail(1) + tail(8)

pub fn encode_eh2_meta_key(koid: &KOID) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_EH2_META.len() + 16);
    out.extend_from_slice(P_EH2_META);
    out.extend_from_slice(&koid.0);
    out
}

pub fn encode_eh2_delta_key(koid: &KOID, generation: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_EH2_DELTA.len() + 16 + 8);
    out.extend_from_slice(P_EH2_DELTA);
    out.extend_from_slice(&koid.0);
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

fn encode_eh2_meta(koid: &KOID, generation: u64, tail_seq: Option<u64>) -> Vec<u8> {
    let mut out = Vec::with_capacity(EH2_META_WIRE_LEN);
    out.push(EVENT_HISTORY_V2_FORMAT);
    out.extend_from_slice(&koid.0);
    out.extend_from_slice(&generation.to_be_bytes());
    match tail_seq {
        Some(seq) => {
            out.push(1);
            out.extend_from_slice(&seq.to_be_bytes());
        }
        None => {
            out.push(0);
            out.extend_from_slice(&0u64.to_be_bytes());
        }
    }
    out
}

fn decode_eh2_meta(raw: &[u8]) -> KResult<(KOID, u64, Option<u64>)> {
    if raw.len() != EH2_META_WIRE_LEN {
        return Err(KError::Codec("invalid eh2 metadata length".into()));
    }
    if raw[0] != EVENT_HISTORY_V2_FORMAT {
        return Err(KError::Codec("unsupported eh2 metadata version".into()));
    }
    let mut k_bytes = [0u8; 16];
    k_bytes.copy_from_slice(&raw[1..17]);
    let generation = u64::from_be_bytes(raw[17..25].try_into().unwrap());
    let tail_seq = match raw[25] {
        0 => None,
        1 => Some(u64::from_be_bytes(raw[26..34].try_into().unwrap())),
        other => {
            return Err(KError::Codec(format!(
                "invalid eh2 metadata tail tag {other}"
            )))
        }
    };
    Ok((KOID(k_bytes), generation, tail_seq))
}

/// Test-only cumulative delta staging helper (R7-03).
/// Production callers MUST use [`HistoryMutationContext`].
#[cfg(test)]
pub fn stage_eh2_delta(
    batch: &mut crate::storage::store::WriteBatch,
    koid: &KOID,
    generation: u64,
    base_refs: &[EventRef],
    delta_refs: Vec<EventRef>,
) -> KResult<()> {
    let base_watermark = base_refs.len() as u64;
    let total_event_count = base_watermark
        .checked_add(delta_refs.len() as u64)
        .ok_or_else(|| KError::Codec("event history v2 total count overflow".into()))?;
    let delta = EventHistoryDeltaV2 {
        base_watermark,
        total_event_count,
        delta_refs,
    };
    let encoded_delta = encode_event_history_v2(&delta)?;
    let encoded_meta = encode_eh2_meta(koid, generation, base_refs.last().map(|r| r.seq));
    batch.puts.push((encode_eh2_meta_key(koid), encoded_meta));
    batch
        .puts
        .push((encode_eh2_delta_key(koid, generation), encoded_delta));
    Ok(())
}

/// Test-only legacy single-delta append helper (R6-03).
/// Production callers MUST use [`HistoryMutationContext`], which tracks uncommitted appends
/// within the same transaction and rejects conflicting keys staged in `WriteBatch`.
#[cfg(test)]
pub fn append_eh2_delta(
    engine: &dyn crate::storage::store::StorageEngine,
    batch: &mut crate::storage::store::WriteBatch,
    koid: &KOID,
    generation: u64,
    base_refs: &[EventRef],
    mut new_refs: Vec<EventRef>,
) -> KResult<usize> {
    let mut cumulative = match engine.get(&encode_eh2_meta_key(koid))? {
        None => Vec::new(),
        Some(raw_meta) => {
            let (actual_koid, actual_gen, expected_tail) = decode_eh2_meta(&raw_meta)?;
            if actual_koid != *koid || actual_gen != generation {
                return Err(KError::Codec(
                    "event history v2 append binding/generation mismatch".into(),
                ));
            }
            if base_refs.last().map(|r| r.seq) != expected_tail {
                return Err(KError::Codec(
                    "event history v2 append base tail sequence mismatch".into(),
                ));
            }
            let raw_delta = engine
                .get(&encode_eh2_delta_key(koid, generation))?
                .ok_or_else(|| {
                    KError::Codec("event history v2 metadata present without delta payload".into())
                })?;
            let existing = decode_event_history_v2(&raw_delta)?;
            if existing.base_watermark != base_refs.len() as u64 {
                return Err(KError::Codec(
                    "event history v2 append base watermark mismatch".into(),
                ));
            }
            existing.delta_refs
        }
    };
    cumulative.append(&mut new_refs);
    let total_delta_len = cumulative.len();
    stage_eh2_delta(batch, koid, generation, base_refs, cumulative)?;
    Ok(total_delta_len)
}

/// Maximum logical events permitted in a single reconstructed/rolled-back V1 history (R5-03).
/// Intentionally distinct from `MAX_EVENT_REFS_PER_DELTA` so a valid `base + delta` history
/// can always be rolled back without hitting the delta cap.
///
/// **Activation architecture note (R5-03):** Before live V2 writes are enabled on hot objects,
/// single-event appends should write immutable checkpointed segments rather than rewriting a
/// single cumulative `hd/` key (avoiding quadratic rewrite amplification on repeated appends).
pub const MAX_LOGICAL_HISTORY_EVENTS: usize = 1_000_000;

pub const P_EH2_FULL_V1: &[u8] = b"hv/";

pub fn encode_eh2_full_v1_key(koid: &KOID) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_EH2_FULL_V1.len() + 16);
    out.extend_from_slice(P_EH2_FULL_V1);
    out.extend_from_slice(&koid.0);
    out
}

pub fn decode_v1_event_refs(raw: &[u8]) -> KResult<Vec<EventRef>> {
    if raw.len() < 4 {
        return Err(KError::Codec("truncated v1 event refs".into()));
    }
    let count = u32::from_be_bytes(raw[0..4].try_into().unwrap()) as usize;
    if count > MAX_LOGICAL_HISTORY_EVENTS {
        return Err(KError::Codec(
            "v1 event refs count exceeds logical history cap".into(),
        ));
    }
    let body = &raw[4..];
    let expected_len = count
        .checked_mul(EVENT_REF_WIRE_LEN)
        .ok_or_else(|| KError::Codec("v1 event refs body length overflow".into()))?;
    if body.len() != expected_len {
        return Err(KError::Codec("invalid v1 event refs body length".into()));
    }
    let mut out = Vec::with_capacity(count);
    for chunk in body.as_chunks::<EVENT_REF_WIRE_LEN>().0 {
        let seq = u64::from_be_bytes(chunk[0..8].try_into().unwrap());
        let kind = event_kind_from_tag(chunk[8])?;
        let commit_ts = u64::from_be_bytes(chunk[9..17].try_into().unwrap());
        out.push(EventRef {
            seq,
            kind,
            commit_ts,
        });
    }
    Ok(out)
}

fn encode_v1_event_refs(refs: &[EventRef]) -> KResult<Vec<u8>> {
    if refs.len() > MAX_LOGICAL_HISTORY_EVENTS {
        return Err(KError::Codec(
            "v1 event refs count exceeds logical history cap".into(),
        ));
    }
    let mut out = Vec::with_capacity(4 + refs.len() * EVENT_REF_WIRE_LEN);
    out.extend_from_slice(&(refs.len() as u32).to_be_bytes());
    for r in refs {
        out.extend_from_slice(&r.seq.to_be_bytes());
        out.push(r.kind.tag());
        out.extend_from_slice(&r.commit_ts.to_be_bytes());
    }
    Ok(out)
}

/// Durable generation-scoped base checkpoint key `hb/<koid>/<generation BE64>` (R7-01).
pub const P_EH2_BASE_CHECKPOINT: &[u8] = b"hb/";
/// Independent persistent generation high-water mark key `hg/<koid>` (R7-02).
pub const P_EH2_GEN_HIGH_WATER: &[u8] = b"hg/";

pub fn encode_eh2_base_checkpoint_key(koid: &KOID, generation: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_EH2_BASE_CHECKPOINT.len() + 16 + 8);
    out.extend_from_slice(P_EH2_BASE_CHECKPOINT);
    out.extend_from_slice(&koid.0);
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

pub fn encode_eh2_high_water_key(koid: &KOID) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_EH2_GEN_HIGH_WATER.len() + 16);
    out.extend_from_slice(P_EH2_GEN_HIGH_WATER);
    out.extend_from_slice(&koid.0);
    out
}

fn read_high_water(
    engine: &dyn crate::storage::store::StorageEngine,
    koid: &KOID,
) -> KResult<Option<u64>> {
    let Some(raw) = engine.get(&encode_eh2_high_water_key(koid))? else {
        return Ok(None);
    };
    if raw.len() != 8 {
        return Err(KError::Codec(
            "invalid eh2 generation high-water mark length".into(),
        ));
    }
    Ok(Some(u64::from_be_bytes(raw.try_into().unwrap())))
}

/// Test-only lossless rollback helper (R7-03). Production callers MUST use
/// [`HistoryMutationContext::rollback_lossless`].
#[cfg(test)]
pub fn stage_eh2_rollback_lossless(
    engine: &dyn crate::storage::store::StorageEngine,
    batch: &mut crate::storage::store::WriteBatch,
    koid: &KOID,
    expected_generation: u64,
    base_refs: &[EventRef],
) -> KResult<Vec<EventRef>> {
    if engine.get(&encode_eh2_meta_key(koid))?.is_none() {
        return Err(KError::Codec(
            "cannot rollback event history v2: missing metadata for koid".into(),
        ));
    }
    let full = reconstruct_event_refs_dual_reader(engine, koid, base_refs, expected_generation)?;
    let encoded_v1 = encode_v1_event_refs(&full)?;
    batch.puts.push((encode_eh2_full_v1_key(koid), encoded_v1));
    batch.dels.push(encode_eh2_meta_key(koid));
    batch
        .dels
        .push(encode_eh2_delta_key(koid, expected_generation));
    Ok(full)
}

/// **Test-only codec experiment (R6-01):** must NOT be used in production to rewrite committed
/// logical `KnowledgeObject` payloads in place, because `Kernel::prove` verifies the committed
/// payload against the serialized historical object. Production rollback requires a new version
/// or a non-mutating migration PR.
#[cfg(test)]
pub fn stage_eh2_rollback_to_canonical_ko(
    engine: &dyn crate::storage::store::StorageEngine,
    batch: &mut crate::storage::store::WriteBatch,
    canonical_obj_key: &[u8],
    expected_generation: u64,
) -> KResult<Vec<EventRef>> {
    let raw_obj = engine
        .get(canonical_obj_key)?
        .ok_or_else(|| KError::Codec("canonical object missing for EH2 rollback".into()))?;
    let mut ko = crate::knowledge::codec::decode_ko_wire(&raw_obj)?;
    let koid = ko.koid;
    if engine.get(&encode_eh2_meta_key(&koid))?.is_none() {
        return Err(KError::Codec(
            "cannot rollback event history v2: missing metadata for koid".into(),
        ));
    }
    let full =
        reconstruct_event_refs_dual_reader(engine, &koid, &ko.event_refs, expected_generation)?;
    ko.event_refs = full.clone();
    batch.puts.push((
        canonical_obj_key.to_vec(),
        crate::knowledge::codec::encode_ko_wire(&ko),
    ));
    batch.dels.push(encode_eh2_meta_key(&koid));
    batch
        .dels
        .push(encode_eh2_delta_key(&koid, expected_generation));
    Ok(full)
}

/// Test-only low-level cleanup helper; unsafe for production rollback because it drops delta
/// events without materializing V1 history (R5-01).
#[cfg(test)]
pub fn stage_eh2_rollback_to_v1(
    batch: &mut crate::storage::store::WriteBatch,
    koid: &KOID,
    generation: u64,
) {
    batch.dels.push(encode_eh2_meta_key(koid));
    batch.dels.push(encode_eh2_delta_key(koid, generation));
}

/// Authoritative mixed-format V1/V2 dual-reader (R2-08 / R5-01 / R7-01):
/// - If `hm/` metadata exists for `koid`, derives `HistoryObjectBinding` directly from persisted
///   `hm/` and `hd/` storage records. If a generation-scoped durable base checkpoint
///   `hb/<koid>/<generation>` exists (R7-01), uses it instead of the caller's old pre-delta base.
/// - If `hm/` is absent and a rolled-back full `hv/` V1 record exists, returns `hv/`.
/// - Otherwise returns canonical V1 `base_refs`.
pub fn reconstruct_event_refs_dual_reader(
    engine: &dyn crate::storage::store::StorageEngine,
    koid: &KOID,
    base_refs: &[EventRef],
    expected_generation: u64,
) -> KResult<Vec<EventRef>> {
    let Some(raw_meta) = engine.get(&encode_eh2_meta_key(koid))? else {
        if let Some(raw_v1) = engine.get(&encode_eh2_full_v1_key(koid))? {
            return decode_v1_event_refs(&raw_v1);
        }
        return Ok(base_refs.to_vec());
    };
    let (actual_koid, actual_generation, expected_tail_seq) = decode_eh2_meta(&raw_meta)?;
    let raw_delta = engine
        .get(&encode_eh2_delta_key(koid, actual_generation))?
        .ok_or_else(|| {
            KError::Codec("event history v2 metadata present without delta payload".into())
        })?;
    let delta = decode_event_history_v2(&raw_delta)?;
    let (effective_base, _) = resolve_effective_base(engine, koid, actual_generation, base_refs)?;
    let binding = HistoryObjectBinding {
        expected_koid: *koid,
        actual_koid,
        expected_generation,
        actual_generation,
        expected_tail_seq,
    };
    reconstruct_event_refs_bound(&binding, &effective_base, &delta)
}

/// R8-01: Single authoritative effective-base resolution shared across read, append, and rollback.
/// Loads `hb/<koid>/<generation>` if present; otherwise returns `supplied_base`.
/// Returns `(effective_base, Option<persisted_checkpoint>)`.
fn resolve_effective_base(
    engine: &dyn crate::storage::store::StorageEngine,
    koid: &KOID,
    generation: u64,
    supplied_base: &[EventRef],
) -> KResult<(Vec<EventRef>, Option<Vec<EventRef>>)> {
    match engine.get(&encode_eh2_base_checkpoint_key(koid, generation))? {
        Some(raw_cp) => {
            let cp = decode_v1_event_refs(&raw_cp)?;
            Ok((cp.clone(), Some(cp)))
        }
        None => Ok((supplied_base.to_vec(), None)),
    }
}

/// Separate byte and delete accounting produced by `HistoryMutationContext::finalize_with_retention`
/// (R8-02, R8-03).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StagedHistoryMetrics {
    pub checkpoint_bytes: usize,
    pub delta_bytes: usize,
    pub meta_bytes: usize,
    pub retired_deletes: usize,
}

enum PendingHistoryState {
    Active {
        generation: u64,
        base_watermark: u64,
        base_tail_seq: Option<u64>,
        delta_refs: Vec<EventRef>,
        /// Durable generation-scoped base checkpoint persisted to `hb/<koid>/<gen>` (R7-01).
        checkpoint_base: Option<Vec<EventRef>>,
        /// R8-02: true only when `checkpoint_base` is newly created/replaced in this tx.
        /// Ordinary appends over an existing `hb/` leave this false and do not rewrite `hb/`.
        checkpoint_dirty: bool,
        /// True when activating a new V2 generation over a rolled-back `hv/` record so
        /// `finalize()` removes the obsolete `hv/` entry atomically (R6-02).
        clear_obsolete_hv: bool,
        /// R8-03: previously committed/active generations retired in this tx.
        retired_generations: Vec<u64>,
    },
    RolledBackV1 {
        generation: u64,
        full_refs: Vec<EventRef>,
        /// R8-03: generations retired during rollback (preserved across same-tx reactivation).
        retired_generations: Vec<u64>,
    },
}

/// Supported transaction-local coordinator for event-history V2 appends and lossless rollbacks
/// (R5-02, R6-02..05, R7-01..04, R8-01..03).
#[derive(Default)]
pub struct HistoryMutationContext {
    entries: std::collections::BTreeMap<KOID, PendingHistoryState>,
}

impl HistoryMutationContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(
        &mut self,
        engine: &dyn crate::storage::store::StorageEngine,
        koid: &KOID,
        generation: u64,
        base_refs: &[EventRef],
        mut new_refs: Vec<EventRef>,
    ) -> KResult<usize> {
        if let Some(existing_entry) = self.entries.get(koid) {
            match existing_entry {
                PendingHistoryState::Active {
                    generation: g,
                    base_watermark,
                    base_tail_seq,
                    delta_refs,
                    checkpoint_base,
                    ..
                } => {
                    if *g != generation {
                        return Err(KError::Codec(
                            "event history v2 conflicting generation in transaction".into(),
                        ));
                    }
                    // R8-01: resolve effective base from pending checkpoint when present so
                    // passing the original canonical base works for subsequent appends too.
                    let (eff_base_wm, eff_base_tail) = match checkpoint_base {
                        Some(cp) => (cp.len() as u64, cp.last().map(|r| r.seq)),
                        None => (base_refs.len() as u64, base_refs.last().map(|r| r.seq)),
                    };
                    if *base_watermark != eff_base_wm || *base_tail_seq != eff_base_tail {
                        return Err(KError::Codec(
                            "event history v2 watermark/tail mismatch in transaction".into(),
                        ));
                    }
                    let new_delta_len =
                        delta_refs
                            .len()
                            .checked_add(new_refs.len())
                            .ok_or_else(|| {
                                KError::Codec("event history v2 delta length overflow".into())
                            })?;
                    let expected_total =
                        eff_base_wm
                            .checked_add(new_delta_len as u64)
                            .ok_or_else(|| {
                                KError::Codec("event history v2 total count overflow".into())
                            })?;
                    validate_delta_header_invariants(eff_base_wm, expected_total, new_delta_len)?;
                }
                PendingHistoryState::RolledBackV1 {
                    full_refs,
                    generation: rolled_gen,
                    retired_generations,
                } => {
                    // R6-02 / R7-01 / R7-02 / R8-03: reactivating V2 after rollback in the same
                    // tx checks overflow, enforces strictly newer generation, persists a new
                    // durable base checkpoint to `hb/<koid>/<generation>`, and preserves retired
                    // generations for safe cleanup.
                    if *rolled_gen == u64::MAX {
                        return Err(KError::Codec(
                            "event history v2 generation overflow (R7-02)".into(),
                        ));
                    }
                    if generation <= *rolled_gen {
                        return Err(KError::Codec(
                            "event history v2 reactivation requires strictly newer generation (R6-02/R7-02)"
                                .into(),
                        ));
                    }
                    if base_refs != full_refs.as_slice() {
                        return Err(KError::Codec(
                            "event history v2 reactivation base does not match rolled-back history (R6-02)"
                                .into(),
                        ));
                    }
                    let base_wm = base_refs.len() as u64;
                    let base_tail = base_refs.last().map(|r| r.seq);
                    let expected_total =
                        base_wm.checked_add(new_refs.len() as u64).ok_or_else(|| {
                            KError::Codec("event history v2 total count overflow".into())
                        })?;
                    validate_delta_header_invariants(base_wm, expected_total, new_refs.len())?;
                    let cp = full_refs.clone();
                    let mut retired = retired_generations.clone();
                    if !retired.contains(rolled_gen) {
                        retired.push(*rolled_gen);
                    }
                    let new_len = new_refs.len();
                    self.entries.insert(
                        *koid,
                        PendingHistoryState::Active {
                            generation,
                            base_watermark: base_wm,
                            base_tail_seq: base_tail,
                            delta_refs: new_refs,
                            checkpoint_base: Some(cp),
                            checkpoint_dirty: true,
                            clear_obsolete_hv: true,
                            retired_generations: retired,
                        },
                    );
                    return Ok(new_len);
                }
            }
            if let Some(PendingHistoryState::Active { delta_refs, .. }) = self.entries.get_mut(koid)
            {
                delta_refs.append(&mut new_refs);
                return Ok(delta_refs.len());
            }
            unreachable!()
        }

        // R6-04: Load AND validate ALL invariants into local variables BEFORE inserting into
        // `self.entries`, so any failure leaves the coordinator completely empty/unchanged.
        let (
            loaded_delta,
            base_wm,
            base_tail,
            checkpoint_base,
            checkpoint_dirty,
            clear_obsolete_hv,
        ) = match engine.get(&encode_eh2_meta_key(koid))? {
            None => {
                // R7-02: enforce persistent generation high-water monotonicity across tx/reopen.
                if let Some(hw) = read_high_water(engine, koid)? {
                    if hw == u64::MAX {
                        return Err(KError::Codec(
                            "event history v2 generation high-water overflow (R7-02)".into(),
                        ));
                    }
                    if generation <= hw {
                        return Err(KError::Codec(format!(
                                "event history v2 generation {generation} must exceed persisted high-water mark {hw} (R7-02)"
                            )));
                    }
                }
                let (cp, cp_dirty, has_hv) = match engine.get(&encode_eh2_full_v1_key(koid))? {
                    Some(raw_v1) => {
                        let existing_v1 = decode_v1_event_refs(&raw_v1)?;
                        if base_refs != existing_v1.as_slice() {
                            return Err(KError::Codec(
                                    "event history v2 stale base history on reactivation over hv/ (R6-02)"
                                        .into(),
                                ));
                        }
                        (Some(existing_v1), true, true)
                    }
                    None => (None, false, false),
                };
                (
                    Vec::new(),
                    base_refs.len() as u64,
                    base_refs.last().map(|r| r.seq),
                    cp,
                    cp_dirty,
                    has_hv,
                )
            }
            Some(raw_meta) => {
                let (actual_koid, actual_gen, expected_tail) = decode_eh2_meta(&raw_meta)?;
                if actual_koid != *koid || actual_gen != generation {
                    return Err(KError::Codec(
                        "event history v2 append binding/generation mismatch".into(),
                    ));
                }
                // R8-01: resolve effective base from persisted hb/ checkpoint BEFORE validating
                // watermark/tail, using the exact same helper as the dual reader.
                let (eff_base, cp) = resolve_effective_base(engine, koid, generation, base_refs)?;
                let eff_wm = eff_base.len() as u64;
                let eff_tail = eff_base.last().map(|r| r.seq);
                if eff_tail != expected_tail {
                    return Err(KError::Codec(
                        "event history v2 append base tail sequence mismatch".into(),
                    ));
                }
                let raw_delta = engine
                    .get(&encode_eh2_delta_key(koid, generation))?
                    .ok_or_else(|| {
                        KError::Codec(
                            "event history v2 metadata present without delta payload".into(),
                        )
                    })?;
                let existing = decode_event_history_v2(&raw_delta)?;
                if existing.base_watermark != eff_wm {
                    return Err(KError::Codec(
                        "event history v2 append base watermark mismatch".into(),
                    ));
                }
                // R8-02: existing hb/ checkpoint is unchanged — do not rewrite it on append.
                (existing.delta_refs, eff_wm, eff_tail, cp, false, false)
            }
        };

        let new_delta_len = loaded_delta
            .len()
            .checked_add(new_refs.len())
            .ok_or_else(|| KError::Codec("event history v2 delta length overflow".into()))?;
        let expected_total = base_wm
            .checked_add(new_delta_len as u64)
            .ok_or_else(|| KError::Codec("event history v2 total count overflow".into()))?;
        validate_delta_header_invariants(base_wm, expected_total, new_delta_len)?;

        let mut delta_refs = loaded_delta;
        delta_refs.append(&mut new_refs);
        let len = delta_refs.len();
        self.entries.insert(
            *koid,
            PendingHistoryState::Active {
                generation,
                base_watermark: base_wm,
                base_tail_seq: base_tail,
                delta_refs,
                checkpoint_base,
                checkpoint_dirty,
                clear_obsolete_hv,
                retired_generations: Vec::new(),
            },
        );
        Ok(len)
    }

    pub fn rollback_lossless(
        &mut self,
        engine: &dyn crate::storage::store::StorageEngine,
        koid: &KOID,
        expected_generation: u64,
        base_refs: &[EventRef],
    ) -> KResult<Vec<EventRef>> {
        let (full, mut retired) = if let Some(pending) = self.entries.get(koid) {
            match pending {
                PendingHistoryState::Active {
                    generation,
                    base_watermark,
                    base_tail_seq,
                    delta_refs,
                    checkpoint_base,
                    retired_generations,
                    ..
                } => {
                    if *generation != expected_generation {
                        return Err(KError::Codec(
                            "event history v2 rollback generation mismatch in transaction".into(),
                        ));
                    }
                    let eff_base = checkpoint_base.as_deref().unwrap_or(base_refs);
                    if *base_watermark != eff_base.len() as u64
                        || *base_tail_seq != eff_base.last().map(|r| r.seq)
                    {
                        return Err(KError::Codec(
                            "event history v2 rollback watermark/tail mismatch".into(),
                        ));
                    }
                    let total_len =
                        eff_base
                            .len()
                            .checked_add(delta_refs.len())
                            .ok_or_else(|| {
                                KError::Codec("event history v2 logical length overflow".into())
                            })?;
                    validate_delta_header_invariants(
                        *base_watermark,
                        total_len as u64,
                        delta_refs.len(),
                    )?;
                    let mut all = Vec::with_capacity(total_len);
                    all.extend_from_slice(eff_base);
                    all.extend_from_slice(delta_refs);
                    (all, retired_generations.clone())
                }
                PendingHistoryState::RolledBackV1 {
                    generation,
                    full_refs,
                    ..
                } => {
                    // R7-02: reject repeated rollback with conflicting expected_generation.
                    if *generation != expected_generation {
                        return Err(KError::Codec(
                            "event history v2 conflicting rollback generation in transaction (R7-02)"
                                .into(),
                        ));
                    }
                    return Ok(full_refs.clone());
                }
            }
        } else {
            if engine.get(&encode_eh2_meta_key(koid))?.is_none() {
                return Err(KError::Codec(
                    "cannot rollback event history v2: missing metadata for koid".into(),
                ));
            }
            (
                reconstruct_event_refs_dual_reader(engine, koid, base_refs, expected_generation)?,
                Vec::new(),
            )
        };
        if full.len() > MAX_LOGICAL_HISTORY_EVENTS {
            return Err(KError::Codec(
                "v1 event refs count exceeds logical history cap".into(),
            ));
        }
        if !retired.contains(&expected_generation) {
            retired.push(expected_generation);
        }
        self.entries.insert(
            *koid,
            PendingHistoryState::RolledBackV1 {
                generation: expected_generation,
                full_refs: full.clone(),
                retired_generations: retired,
            },
        );
        Ok(full)
    }

    pub fn finalize(self, batch: &mut crate::storage::store::WriteBatch) -> KResult<()> {
        let _ = self.finalize_with_retention(batch, false)?;
        Ok(())
    }

    /// Finalize pending mutations with explicit snapshot retention control (R8-02, R8-03).
    /// When `retain_snapshots` is `true`, retired `hd/` and `hb/` keys are preserved for
    /// snapshot readers instead of deleted. Returns separate byte counts for checkpoints,
    /// deltas, and metadata.
    pub fn finalize_with_retention(
        self,
        batch: &mut crate::storage::store::WriteBatch,
        retain_snapshots: bool,
    ) -> KResult<StagedHistoryMetrics> {
        let mut dels: Vec<Vec<u8>> = Vec::new();
        let mut puts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut put_keys: std::collections::BTreeSet<Vec<u8>> = std::collections::BTreeSet::new();
        let mut metrics = StagedHistoryMetrics::default();

        for (koid, state) in self.entries {
            match state {
                PendingHistoryState::Active {
                    generation,
                    base_watermark,
                    base_tail_seq,
                    delta_refs,
                    checkpoint_base,
                    checkpoint_dirty,
                    clear_obsolete_hv,
                    retired_generations,
                } => {
                    let total_event_count = base_watermark
                        .checked_add(delta_refs.len() as u64)
                        .ok_or_else(|| {
                            KError::Codec("event history v2 total count overflow".into())
                        })?;
                    validate_delta_header_invariants(
                        base_watermark,
                        total_event_count,
                        delta_refs.len(),
                    )?;
                    let encoded_delta = encode_event_history_v2(&EventHistoryDeltaV2 {
                        base_watermark,
                        total_event_count,
                        delta_refs,
                    })?;
                    let encoded_meta = encode_eh2_meta(&koid, generation, base_tail_seq);
                    metrics.delta_bytes = metrics.delta_bytes.saturating_add(encoded_delta.len());
                    metrics.meta_bytes = metrics.meta_bytes.saturating_add(encoded_meta.len());
                    let m_key = encode_eh2_meta_key(&koid);
                    let d_key = encode_eh2_delta_key(&koid, generation);
                    let hg_key = encode_eh2_high_water_key(&koid);
                    put_keys.insert(m_key.clone());
                    put_keys.insert(d_key.clone());
                    put_keys.insert(hg_key.clone());
                    puts.push((m_key, encoded_meta));
                    puts.push((d_key, encoded_delta));
                    puts.push((hg_key, generation.to_be_bytes().to_vec()));
                    // R8-02: only emit hb/ checkpoint when newly created/replaced in this tx.
                    if checkpoint_dirty {
                        if let Some(cp) = checkpoint_base {
                            let cp_key = encode_eh2_base_checkpoint_key(&koid, generation);
                            let encoded_cp = encode_v1_event_refs(&cp)?;
                            metrics.checkpoint_bytes =
                                metrics.checkpoint_bytes.saturating_add(encoded_cp.len());
                            put_keys.insert(cp_key.clone());
                            puts.push((cp_key, encoded_cp));
                        }
                    }
                    if clear_obsolete_hv {
                        dels.push(encode_eh2_full_v1_key(&koid));
                    }
                    // R8-03: retire superseded generations safely unless snapshots are retained.
                    if !retain_snapshots {
                        for old_gen in retired_generations {
                            if old_gen != generation {
                                dels.push(encode_eh2_delta_key(&koid, old_gen));
                                dels.push(encode_eh2_base_checkpoint_key(&koid, old_gen));
                                metrics.retired_deletes = metrics.retired_deletes.saturating_add(2);
                            }
                        }
                    }
                }
                PendingHistoryState::RolledBackV1 {
                    generation,
                    full_refs,
                    retired_generations,
                } => {
                    let v1_key = encode_eh2_full_v1_key(&koid);
                    let hg_key = encode_eh2_high_water_key(&koid);
                    let encoded_v1 = encode_v1_event_refs(&full_refs)?;
                    metrics.checkpoint_bytes =
                        metrics.checkpoint_bytes.saturating_add(encoded_v1.len());
                    put_keys.insert(v1_key.clone());
                    put_keys.insert(hg_key.clone());
                    puts.push((v1_key, encoded_v1));
                    puts.push((hg_key, generation.to_be_bytes().to_vec()));
                    dels.push(encode_eh2_meta_key(&koid));
                    if !retain_snapshots {
                        for old_gen in retired_generations {
                            dels.push(encode_eh2_delta_key(&koid, old_gen));
                            dels.push(encode_eh2_base_checkpoint_key(&koid, old_gen));
                            metrics.retired_deletes = metrics.retired_deletes.saturating_add(2);
                        }
                    }
                }
            }
        }

        // R6-03 / R7-03: reject conflicting history keys already staged in `batch` BEFORE
        // mutating `batch`, so a failed finalization leaves caller's WriteBatch unchanged.
        let mut staged_keys: std::collections::BTreeSet<&[u8]> = std::collections::BTreeSet::new();
        for (k, _) in &batch.puts {
            staged_keys.insert(k.as_slice());
        }
        for k in &batch.dels {
            staged_keys.insert(k.as_slice());
        }
        for (k, _) in &puts {
            if staged_keys.contains(k.as_slice()) {
                return Err(KError::Codec(
                    "conflicting history key already staged in WriteBatch (R6-03/R7-03)".into(),
                ));
            }
        }
        for k in &dels {
            if staged_keys.contains(k.as_slice()) {
                return Err(KError::Codec(
                    "conflicting history delete key already staged in WriteBatch (R6-03/R7-03)"
                        .into(),
                ));
            }
        }

        batch
            .dels
            .extend(dels.into_iter().filter(|k| !put_keys.contains(k)));
        batch.puts.extend(puts);
        Ok(metrics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T12 (P1-09): Immutable hardcoded golden bytes independent of the encoder.
    /// `base_watermark = 10`, `total_event_count = 11`, `delta_count = 1`,
    /// single ref: `seq = 42 (0x2a)`, `kind = Updated (1)`, `commit_ts = 1_700_000_000 (0x6553_f100)`.
    const GOLDEN_EH2_ONE_REF: [u8; 42] = [
        b'E', b'H', b'2', 0x00, // magic
        0x01, // format v1
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, // base_watermark = 10
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0b, // total_event_count = 11
        0x00, 0x00, 0x00, 0x01, // delta_count = 1
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2a, // seq = 42
        0x01, // EventKind::Updated
        0x00, 0x00, 0x00, 0x00, 0x65, 0x53, 0xf1, 0x00, // commit_ts = 1_700_000_000
    ];

    #[test]
    fn t12_immutable_golden_fixture_matches_encoder_and_decoder() {
        let expected = EventHistoryDeltaV2 {
            base_watermark: 10,
            total_event_count: 11,
            delta_refs: vec![EventRef {
                seq: 42,
                kind: EventKind::Updated,
                commit_ts: 1_700_000_000,
            }],
        };
        assert_eq!(
            decode_event_history_v2(&GOLDEN_EH2_ONE_REF).unwrap(),
            expected
        );
        assert_eq!(
            encode_event_history_v2(&expected).unwrap(),
            GOLDEN_EH2_ONE_REF
        );
    }

    #[test]
    fn t11_bound_reconstruction_rejects_wrong_koid_generation_or_tail_seq() {
        let k_a = KOID(1u128.to_be_bytes());
        let k_b = KOID(2u128.to_be_bytes());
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
        let good = HistoryObjectBinding {
            expected_koid: k_a,
            actual_koid: k_a,
            expected_generation: 7,
            actual_generation: 7,
            expected_tail_seq: Some(2),
        };
        assert_eq!(
            reconstruct_event_refs_bound(&good, &base, &delta)
                .unwrap()
                .len(),
            3
        );

        // Same base length, WRONG KOID -> must reject!
        let wrong_koid = HistoryObjectBinding {
            actual_koid: k_b,
            ..good
        };
        assert!(reconstruct_event_refs_bound(&wrong_koid, &base, &delta).is_err());

        // WRONG generation -> must reject!
        let wrong_gen = HistoryObjectBinding {
            actual_generation: 8,
            ..good
        };
        assert!(reconstruct_event_refs_bound(&wrong_gen, &base, &delta).is_err());

        // WRONG tail sequence -> must reject!
        let wrong_tail = HistoryObjectBinding {
            expected_tail_seq: Some(99),
            ..good
        };
        assert!(reconstruct_event_refs_bound(&wrong_tail, &base, &delta).is_err());
    }

    #[test]
    fn red_team_rejects_oom_bomb_bad_magic_bad_version_trailing_and_bad_kind() {
        let mut bomb = Vec::new();
        bomb.extend_from_slice(EVENT_HISTORY_V2_MAGIC);
        bomb.push(EVENT_HISTORY_V2_FORMAT);
        bomb.extend_from_slice(&0u64.to_be_bytes());
        bomb.extend_from_slice(&(u32::MAX as u64).to_be_bytes());
        bomb.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_event_history_v2(&bomb).is_err());

        let mut bad_magic = GOLDEN_EH2_ONE_REF;
        bad_magic[0] = b'X';
        assert!(decode_event_history_v2(&bad_magic).is_err());

        let mut bad_ver = GOLDEN_EH2_ONE_REF;
        bad_ver[4] = 9;
        assert!(decode_event_history_v2(&bad_ver).is_err());

        let mut bad_kind = GOLDEN_EH2_ONE_REF;
        bad_kind[EVENT_HISTORY_V2_HEADER_LEN + 8] = 250;
        assert!(decode_event_history_v2(&bad_kind).is_err());

        let mut trailing = GOLDEN_EH2_ONE_REF.to_vec();
        trailing.push(0xFF);
        assert!(decode_event_history_v2(&trailing).is_err());

        assert!(decode_event_history_v2(&GOLDEN_EH2_ONE_REF[..10]).is_err());
    }

    #[test]
    fn r2_08_reconstruct_rejects_invalid_total_excessive_delta_and_overflow() {
        let k = KOID(1u128.to_be_bytes());
        let base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];
        let binding = HistoryObjectBinding {
            expected_koid: k,
            actual_koid: k,
            expected_generation: 1,
            actual_generation: 1,
            expected_tail_seq: Some(1),
        };
        let one_ref = EventRef {
            seq: 2,
            kind: EventKind::Updated,
            commit_ts: 200,
        };

        // 1. Inconsistent total_event_count on a publicly constructed delta.
        let bad_total = EventHistoryDeltaV2 {
            base_watermark: 1,
            total_event_count: 99,
            delta_refs: vec![one_ref.clone()],
        };
        let err = reconstruct_event_refs_bound(&binding, &base, &bad_total)
            .expect_err("inconsistent total_event_count must be rejected");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("total_event_count")));

        // 2. Arithmetic overflow: base_watermark = u64::MAX with 1 delta ref.
        let overflow = EventHistoryDeltaV2 {
            base_watermark: u64::MAX,
            total_event_count: 0,
            delta_refs: vec![one_ref.clone()],
        };
        let err = reconstruct_event_refs_bound(&binding, &base, &overflow)
            .expect_err("overflow in base_watermark + delta_count must be rejected");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("overflow")));
        assert!(encode_event_history_v2(&overflow).is_err());

        // 3. Excessive delta length (> MAX_EVENT_REFS_PER_DELTA).
        let huge = EventHistoryDeltaV2 {
            base_watermark: 1,
            total_event_count: 1 + (MAX_EVENT_REFS_PER_DELTA as u64) + 1,
            delta_refs: vec![one_ref; MAX_EVENT_REFS_PER_DELTA + 1],
        };
        let err = reconstruct_event_refs_bound(&binding, &base, &huge)
            .expect_err("excessive delta length must be rejected");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("exceeds max")));
    }

    #[test]
    fn r2_08_dual_reader_derives_binding_from_storage_and_supports_v1_rollback() {
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k_a = KOID(10u128.to_be_bytes());
        let k_b = KOID(20u128.to_be_bytes());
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
        let delta_refs = vec![EventRef {
            seq: 3,
            kind: EventKind::ClaimAsserted,
            commit_ts: 300,
        }];

        // 1. V1-only object (no hm/ metadata): dual-reader returns canonical V1 base refs.
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k_a, &base, 5).unwrap(),
            base
        );

        // 2. Stage authoritative hm/ metadata + hd/ V2 delta atomically in one WriteBatch.
        let mut b = WriteBatch::default();
        stage_eh2_delta(&mut b, &k_a, 5, &base, delta_refs.clone()).unwrap();
        engine.write_batch(&b).unwrap();

        let reconstructed = reconstruct_event_refs_dual_reader(&engine, &k_a, &base, 5).unwrap();
        assert_eq!(reconstructed.len(), 3);
        assert_eq!(&reconstructed[..2], base.as_slice());
        assert_eq!(&reconstructed[2..], delta_refs.as_slice());

        // 3. Wrong expected generation -> rejected from persisted binding.
        assert!(reconstruct_event_refs_dual_reader(&engine, &k_a, &base, 6).is_err());

        // 4. Tampered hm/ metadata pointing at another KOID -> rejected.
        let mut tamper = WriteBatch::default();
        tamper
            .puts
            .push((encode_eh2_meta_key(&k_a), encode_eh2_meta(&k_b, 5, Some(2))));
        engine.write_batch(&tamper).unwrap();
        assert!(reconstruct_event_refs_dual_reader(&engine, &k_a, &base, 5).is_err());

        // 5. Restore valid hm/ metadata, delete hd/ payload -> rejected loudly (no silent drop).
        let mut restore = WriteBatch::default();
        restore
            .puts
            .push((encode_eh2_meta_key(&k_a), encode_eh2_meta(&k_a, 5, Some(2))));
        restore.dels.push(encode_eh2_delta_key(&k_a, 5));
        engine.write_batch(&restore).unwrap();
        assert!(reconstruct_event_refs_dual_reader(&engine, &k_a, &base, 5).is_err());

        // 6. Clean rollback to V1 removes hm/ and hd/; dual-reader returns canonical V1 base refs.
        let mut rb = WriteBatch::default();
        stage_eh2_rollback_to_v1(&mut rb, &k_a, 5);
        engine.write_batch(&rb).unwrap();
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k_a, &base, 5).unwrap(),
            base
        );
    }

    /// R4-02 & R4-03: Repeated `append_eh2_delta` never drops previously committed events;
    /// stale/incorrect generation rollback is rejected; lossless rollback writes the complete
    /// logical history to `hv/` and removes `hm/`+`hd/` atomically in one `WriteBatch`.
    #[test]
    fn r4_02_r4_03_lossless_rollback_and_cumulative_repeated_appends() {
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k = KOID(77u128.to_be_bytes());
        let base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];
        let ev2 = EventRef {
            seq: 2,
            kind: EventKind::Updated,
            commit_ts: 200,
        };
        let ev3 = EventRef {
            seq: 3,
            kind: EventKind::ClaimAsserted,
            commit_ts: 300,
        };

        // Repeated append #1 (ev2) and #2 (ev3) -> cumulative delta has BOTH [ev2, ev3].
        let mut b1 = WriteBatch::default();
        assert_eq!(
            append_eh2_delta(&engine, &mut b1, &k, 9, &base, vec![ev2.clone()]).unwrap(),
            1
        );
        engine.write_batch(&b1).unwrap();

        let mut b2 = WriteBatch::default();
        assert_eq!(
            append_eh2_delta(&engine, &mut b2, &k, 9, &base, vec![ev3.clone()]).unwrap(),
            2
        );
        engine.write_batch(&b2).unwrap();

        let before = reconstruct_event_refs_dual_reader(&engine, &k, &base, 9).unwrap();
        assert_eq!(before, vec![base[0].clone(), ev2.clone(), ev3.clone()]);

        // Multiple-generation guard: appending with wrong generation MUST fail loudly.
        let mut bad_gen_b = WriteBatch::default();
        assert!(
            append_eh2_delta(&engine, &mut bad_gen_b, &k, 10, &base, vec![ev3.clone()]).is_err()
        );

        // Incorrect rollback generation MUST fail loudly without touching storage.
        let mut bad_rb = WriteBatch::default();
        assert!(stage_eh2_rollback_lossless(&engine, &mut bad_rb, &k, 8, &base).is_err());
        assert!(engine.get(&encode_eh2_meta_key(&k)).unwrap().is_some());
        assert!(engine.get(&encode_eh2_full_v1_key(&k)).unwrap().is_none());

        // Lossless rollback writes complete [base[0], ev2, ev3] into hv/ and clears hm/+hd/.
        let mut rb = WriteBatch::default();
        let rolled = stage_eh2_rollback_lossless(&engine, &mut rb, &k, 9, &base).unwrap();
        assert_eq!(rolled, before);
        engine.write_batch(&rb).unwrap();

        assert!(engine.get(&encode_eh2_meta_key(&k)).unwrap().is_none());
        assert!(engine.get(&encode_eh2_delta_key(&k, 9)).unwrap().is_none());
        let raw_v1 = engine.get(&encode_eh2_full_v1_key(&k)).unwrap().unwrap();
        let after = decode_v1_event_refs(&raw_v1).unwrap();
        assert_eq!(after, before, "lossless rollback must preserve every event");
    }

    /// R5-01: After lossless rollback, the NORMAL `reconstruct_event_refs_dual_reader` returns
    /// every event (never truncating to the old pre-delta base), and `stage_eh2_rollback_to_canonical_ko`
    /// materializes the complete history onto a real `KnowledgeObject` readable via `decode_ko_wire`.
    #[test]
    fn r5_01_rollback_readable_via_dual_reader_and_canonical_ko_decoder() {
        use crate::knowledge::codec::{decode_ko_wire, encode_ko_wire};
        use crate::knowledge::kom::{KnowledgeObject, Metadata, SecurityDescriptor};
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k = KOID(88u128.to_be_bytes());
        let mut ko = KnowledgeObject::new(
            k,
            Metadata {
                type_name: "note".into(),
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
        let ev1 = EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        };
        let ev2 = EventRef {
            seq: 2,
            kind: EventKind::Updated,
            commit_ts: 200,
        };
        let ev3 = EventRef {
            seq: 3,
            kind: EventKind::ClaimAsserted,
            commit_ts: 300,
        };
        ko.event_refs = vec![ev1.clone()];
        let obj_key = b"obj/88".to_vec();

        let mut b = WriteBatch::default();
        b.puts.push((obj_key.clone(), encode_ko_wire(&ko)));
        stage_eh2_delta(
            &mut b,
            &k,
            4,
            &ko.event_refs,
            vec![ev2.clone(), ev3.clone()],
        )
        .unwrap();
        engine.write_batch(&b).unwrap();

        // 1. Auxiliary hv/ rollback is read directly by reconstruct_event_refs_dual_reader.
        let mut rb_hv = WriteBatch::default();
        stage_eh2_rollback_lossless(&engine, &mut rb_hv, &k, 4, &ko.event_refs).unwrap();
        engine.write_batch(&rb_hv).unwrap();
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &ko.event_refs, 4).unwrap(),
            vec![ev1.clone(), ev2.clone(), ev3.clone()],
            "dual-reader MUST consume hv/ after rollback instead of returning old base"
        );

        // 2. Canonical KO rollback writes full history onto the real KnowledgeObject for legacy V1 readers.
        let mut b2 = WriteBatch::default();
        stage_eh2_delta(
            &mut b2,
            &k,
            5,
            &ko.event_refs,
            vec![ev2.clone(), ev3.clone()],
        )
        .unwrap();
        engine.write_batch(&b2).unwrap();
        let mut rb_ko = WriteBatch::default();
        stage_eh2_rollback_to_canonical_ko(&engine, &mut rb_ko, &obj_key, 5).unwrap();
        engine.write_batch(&rb_ko).unwrap();

        let legacy_ko = decode_ko_wire(&engine.get(&obj_key).unwrap().unwrap()).unwrap();
        assert_eq!(
            legacy_ko.event_refs,
            vec![ev1, ev2, ev3],
            "legacy V1 decoder must see every event after canonical KO rollback"
        );
    }

    /// R5-02: `HistoryMutationContext` sees earlier appends within the same batch for
    /// 2, 10, and 1,000 appends, supports mixed append+rollback, rejects conflicting
    /// generations, and leaves pending state intact on validation errors.
    #[test]
    fn r5_02_history_mutation_context_same_batch_2_10_1000_mixed_and_conflict() {
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];
        for n in [2usize, 10, 1_000] {
            let engine = MemoryEngine::new();
            let k = KOID((n as u128).to_be_bytes());
            let mut ctx = HistoryMutationContext::new();
            for i in 0..n {
                let len = ctx
                    .append(
                        &engine,
                        &k,
                        3,
                        &base,
                        vec![EventRef {
                            seq: (i + 2) as u64,
                            kind: EventKind::Updated,
                            commit_ts: (i as u64 + 2) * 10,
                        }],
                    )
                    .unwrap();
                assert_eq!(len, i + 1);
            }
            // Conflicting generation must fail loudly without mutating pending state.
            assert!(ctx
                .append(
                    &engine,
                    &k,
                    99,
                    &base,
                    vec![EventRef {
                        seq: 9999,
                        kind: EventKind::Audit,
                        commit_ts: 9999,
                    }],
                )
                .is_err());

            let mut batch = WriteBatch::default();
            ctx.finalize(&mut batch).unwrap();
            engine.write_batch(&batch).unwrap();

            let full = reconstruct_event_refs_dual_reader(&engine, &k, &base, 3).unwrap();
            assert_eq!(full.len(), 1 + n);
            assert_eq!(full.last().unwrap().seq, (n + 1) as u64);
        }

        // Mixed append + rollback in the same transaction preserves all events cleanly.
        let engine = MemoryEngine::new();
        let k = KOID(5000u128.to_be_bytes());
        let mut ctx = HistoryMutationContext::new();
        ctx.append(
            &engine,
            &k,
            7,
            &base,
            vec![EventRef {
                seq: 2,
                kind: EventKind::Updated,
                commit_ts: 200,
            }],
        )
        .unwrap();
        let rolled = ctx.rollback_lossless(&engine, &k, 7, &base).unwrap();
        assert_eq!(rolled.len(), 2);
        // Append after rollback in same tx MUST fail loudly.
        assert!(ctx
            .append(
                &engine,
                &k,
                7,
                &base,
                vec![EventRef {
                    seq: 3,
                    kind: EventKind::Updated,
                    commit_ts: 300,
                }],
            )
            .is_err());
        let mut batch = WriteBatch::default();
        ctx.finalize(&mut batch).unwrap();
        engine.write_batch(&batch).unwrap();
        assert!(engine.get(&encode_eh2_meta_key(&k)).unwrap().is_none());
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &base, 7)
                .unwrap()
                .len(),
            2
        );
    }

    /// R6-02, R6-03, R6-04, R6-05:
    /// - Full lifecycle: V1 -> V2 -> append -> rollback -> V2 (new gen, full base) -> append -> rollback
    ///   keeps every event visible without duplication or loss and clears obsolete `hv/` on reactivation.
    /// - Stale base over `hv/` is rejected loudly.
    /// - Failed first append leaves coordinator empty (`finalize` emits 0 puts and 0 dels).
    /// - Conflicting history key already staged in `WriteBatch` is rejected by `finalize`.
    /// - Combined `base + delta > MAX_LOGICAL_HISTORY_EVENTS` is rejected before allocation.
    #[test]
    fn r6_lifecycle_rollback_reactivate_no_pending_on_err_and_batch_conflict() {
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k = KOID(6060u128.to_be_bytes());
        let ev = |seq| EventRef {
            seq,
            kind: EventKind::Updated,
            commit_ts: seq * 100,
        };
        let v1_base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];

        // R6-04: Failed first append on fresh coordinator -> finalize emits completely empty batch.
        let mut bad_ctx = HistoryMutationContext::new();
        assert!(bad_ctx
            .append(
                &engine,
                &k,
                1,
                &v1_base,
                vec![ev(2); MAX_EVENT_REFS_PER_DELTA + 1],
            )
            .is_err());
        let mut empty_batch = WriteBatch::default();
        bad_ctx.finalize(&mut empty_batch).unwrap();
        assert!(empty_batch.puts.is_empty());
        assert!(empty_batch.dels.is_empty());

        // Lifecycle step 1: V1 -> V2 (gen 1) -> append ev(2), ev(3) -> rollback.
        let mut c1 = HistoryMutationContext::new();
        c1.append(&engine, &k, 1, &v1_base, vec![ev(2)]).unwrap();
        c1.append(&engine, &k, 1, &v1_base, vec![ev(3)]).unwrap();
        let mut b1 = WriteBatch::default();
        c1.finalize(&mut b1).unwrap();
        engine.write_batch(&b1).unwrap();

        let mut rb1 = HistoryMutationContext::new();
        let rolled1 = rb1.rollback_lossless(&engine, &k, 1, &v1_base).unwrap();
        assert_eq!(
            rolled1.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let mut b_rb1 = WriteBatch::default();
        rb1.finalize(&mut b_rb1).unwrap();
        engine.write_batch(&b_rb1).unwrap();
        assert!(engine.get(&encode_eh2_full_v1_key(&k)).unwrap().is_some());

        // R6-02: Reactivating with STALE base (only [ev1]) over hv/([1,2,3]) MUST fail loudly!
        let mut stale_ctx = HistoryMutationContext::new();
        assert!(stale_ctx
            .append(&engine, &k, 2, &v1_base, vec![ev(4)])
            .is_err());
        let mut stale_batch = WriteBatch::default();
        stale_ctx.finalize(&mut stale_batch).unwrap();
        assert!(stale_batch.puts.is_empty() && stale_batch.dels.is_empty());

        // Lifecycle step 2: Reactivate V2 (gen 2) with full base [1,2,3] -> append ev(4) -> obsolete hv/ cleared!
        let mut c2 = HistoryMutationContext::new();
        c2.append(&engine, &k, 2, &rolled1, vec![ev(4)]).unwrap();
        let mut b2 = WriteBatch::default();
        c2.finalize(&mut b2).unwrap();
        engine.write_batch(&b2).unwrap();
        assert!(
            engine.get(&encode_eh2_full_v1_key(&k)).unwrap().is_none(),
            "obsolete hv/ must be cleared when new V2 generation activates"
        );
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &rolled1, 2)
                .unwrap()
                .iter()
                .map(|r| r.seq)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );

        // Lifecycle step 3: Second rollback preserves [1,2,3,4] without duplication or loss.
        let mut rb2 = HistoryMutationContext::new();
        let rolled2 = rb2.rollback_lossless(&engine, &k, 2, &rolled1).unwrap();
        assert_eq!(
            rolled2.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        let mut b_rb2 = WriteBatch::default();
        rb2.finalize(&mut b_rb2).unwrap();
        engine.write_batch(&b_rb2).unwrap();
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &v1_base, 2)
                .unwrap()
                .iter()
                .map(|r| r.seq)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );

        // R6-03: Conflicting key already staged in WriteBatch is rejected by finalize().
        let mut conflict_batch = WriteBatch::default();
        conflict_batch
            .puts
            .push((encode_eh2_meta_key(&k), b"other-coord".to_vec()));
        let mut c3 = HistoryMutationContext::new();
        c3.append(&engine, &k, 3, &rolled2, vec![ev(5)]).unwrap();
        assert!(c3.finalize(&mut conflict_batch).is_err());

        // R6-05: Combined base + delta > MAX_LOGICAL_HISTORY_EVENTS rejected before allocation.
        let huge_base = vec![ev(1); MAX_LOGICAL_HISTORY_EVENTS];
        let mut over_ctx = HistoryMutationContext::new();
        let err = over_ctx
            .append(
                &engine,
                &KOID(9999u128.to_be_bytes()),
                1,
                &huge_base,
                vec![ev(2)],
            )
            .expect_err("combined base+delta exceeding logical cap must be rejected");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("logical length")));
    }

    /// R7-01: Full reactivation lifecycle without retaining ANY rolled-back history
    /// vectors in memory across reopen.
    #[test]
    fn r7_01_durable_checkpoint_survives_discard_and_reopen_without_retained_vectors() {
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k = KOID(7101u128.to_be_bytes());
        let ev = |seq| EventRef {
            seq,
            kind: EventKind::Updated,
            commit_ts: seq * 100,
        };
        let canonical_base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];

        // Step 2: Activate gen 1 with [2, 3].
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 1, &canonical_base, vec![ev(2), ev(3)])
                .unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        // Step 3: Roll back gen 1.
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.rollback_lossless(&engine, &k, 1, &canonical_base)
                .unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        // Step 4: Reactivate gen 2 with [4] using persisted hv/.
        {
            let mut ctx = HistoryMutationContext::new();
            let hv_base =
                decode_v1_event_refs(&engine.get(&encode_eh2_full_v1_key(&k)).unwrap().unwrap())
                    .unwrap();
            ctx.append(&engine, &k, 2, &hv_base, vec![ev(4)]).unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        // Step 5-7: Discard all intermediate history vectors; reconstruct using ONLY original [1]!
        assert!(
            engine.get(&encode_eh2_full_v1_key(&k)).unwrap().is_none(),
            "obsolete hv/ must be cleared on reactivation"
        );
        assert!(
            engine
                .get(&encode_eh2_base_checkpoint_key(&k, 2))
                .unwrap()
                .is_some(),
            "durable generation-scoped hb/ checkpoint must be persisted"
        );
        // Step 8: Reconstruct [1, 2, 3, 4] from canonical_base [1] ONLY.
        let rec = reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap();
        assert_eq!(
            rec.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );

        // Step 9-10: Roll back gen 2 using ONLY canonical_base [1] and verify [1, 2, 3, 4].
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.rollback_lossless(&engine, &k, 2, &canonical_base)
                .unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        let after_rb = reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap();
        assert_eq!(
            after_rb.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );

        // Same-transaction rollback -> reactivate persists hb/ checkpoint too.
        let k2 = KOID(7102u128.to_be_bytes());
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k2, 1, &canonical_base, vec![ev(2)])
                .unwrap();
            let full = ctx
                .rollback_lossless(&engine, &k2, 1, &canonical_base)
                .unwrap();
            ctx.append(&engine, &k2, 2, &full, vec![ev(3)]).unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        let rec2 = reconstruct_event_refs_dual_reader(&engine, &k2, &canonical_base, 2).unwrap();
        assert_eq!(
            rec2.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    /// R7-02: Persistent high-water generation monotonicity rejects reuse, stale gen, overflow,
    /// and conflicting repeated rollback inside the same mutation context.
    #[test]
    fn r7_02_persistent_high_water_blocks_reuse_stale_overflow_and_conflicting_rollback() {
        use crate::storage::store::{MemoryEngine, StorageEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k = KOID(7201u128.to_be_bytes());
        let base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];
        let ev2 = EventRef {
            seq: 2,
            kind: EventKind::Updated,
            commit_ts: 200,
        };

        let mut ctx = HistoryMutationContext::new();
        ctx.append(&engine, &k, 5, &base, vec![ev2.clone()])
            .unwrap();
        ctx.rollback_lossless(&engine, &k, 5, &base).unwrap();
        // Conflicting repeated rollback inside same context -> REJECTED!
        assert!(ctx.rollback_lossless(&engine, &k, 6, &base).is_err());
        let mut b = WriteBatch::default();
        ctx.finalize(&mut b).unwrap();
        engine.write_batch(&b).unwrap();

        let hv_base =
            decode_v1_event_refs(&engine.get(&encode_eh2_full_v1_key(&k)).unwrap().unwrap())
                .unwrap();
        // Reuse same gen (5) -> REJECTED.
        let mut reuse = HistoryMutationContext::new();
        assert!(reuse
            .append(&engine, &k, 5, &hv_base, vec![ev2.clone()])
            .is_err());
        // Stale gen (4) -> REJECTED.
        let mut stale = HistoryMutationContext::new();
        assert!(stale
            .append(&engine, &k, 4, &hv_base, vec![ev2.clone()])
            .is_err());
        // Newer gen (6) -> ACCEPTED.
        let mut good = HistoryMutationContext::new();
        assert!(good
            .append(&engine, &k, 6, &hv_base, vec![ev2.clone()])
            .is_ok());

        // Overflow at u64::MAX -> REJECTED.
        let k_ov = KOID(7202u128.to_be_bytes());
        let mut ov = WriteBatch::default();
        ov.puts.push((
            encode_eh2_high_water_key(&k_ov),
            u64::MAX.to_be_bytes().to_vec(),
        ));
        engine.write_batch(&ov).unwrap();
        let mut ov_ctx = HistoryMutationContext::new();
        assert!(ov_ctx
            .append(&engine, &k_ov, u64::MAX, &base, vec![ev2])
            .is_err());
    }

    /// R7-03: Failed finalize leaves caller's original WriteBatch completely unchanged.
    #[test]
    fn r7_03_failed_finalize_leaves_original_write_batch_unchanged() {
        use crate::storage::store::{MemoryEngine, WriteBatch};

        let engine = MemoryEngine::new();
        let k = KOID(7301u128.to_be_bytes());
        let base = vec![EventRef {
            seq: 1,
            kind: EventKind::Created,
            commit_ts: 100,
        }];
        let mut ctx = HistoryMutationContext::new();
        ctx.append(
            &engine,
            &k,
            1,
            &base,
            vec![EventRef {
                seq: 2,
                kind: EventKind::Updated,
                commit_ts: 200,
            }],
        )
        .unwrap();

        let mut batch = WriteBatch::default();
        batch
            .puts
            .push((encode_eh2_meta_key(&k), b"pre-existing".to_vec()));
        batch.dels.push(b"other/key".to_vec());
        let before_puts = batch.puts.clone();
        let before_dels = batch.dels.clone();

        assert!(ctx.finalize(&mut batch).is_err());
        assert_eq!(batch.puts, before_puts);
        assert_eq!(batch.dels, before_dels);
    }

    /// R7-04: Shared `validate_delta_header_invariants` enforces `MAX_LOGICAL_HISTORY_EVENTS`
    /// identically at max-1, max, max+1, overflow, and valid delta + excessive combined base.
    #[test]
    fn r7_04_shared_validator_boundaries_minus_one_exact_plus_one_overflow_and_combined() {
        let max = MAX_LOGICAL_HISTORY_EVENTS as u64;
        // max - 1 -> valid
        assert!(validate_delta_header_invariants(max - 2, max - 1, 1).is_ok());
        // exact max -> valid
        assert!(validate_delta_header_invariants(max - 1, max, 1).is_ok());
        // max + 1 -> rejected
        assert!(validate_delta_header_invariants(max, max + 1, 1).is_err());
        // arithmetic overflow -> rejected
        assert!(validate_delta_header_invariants(u64::MAX, 0, 1).is_err());
        // valid 1-ref delta with excessive combined base + delta -> rejected by encoder too!
        let err = encode_event_history_v2(&EventHistoryDeltaV2 {
            base_watermark: max,
            total_event_count: max + 1,
            delta_refs: vec![EventRef {
                seq: 1,
                kind: EventKind::Updated,
                commit_ts: 1,
            }],
        })
        .expect_err("encoder must reject combined base + delta exceeding logical cap");
        assert!(matches!(err, KError::Codec(ref m) if m.contains("logical length")));
    }

    /// R8-01: Full 9-step lifecycle using one authoritative effective-base resolution helper
    /// across read, fresh-context append, pending append, and rollback.
    #[test]
    fn r8_01_checkpoint_read_then_fresh_append_and_rollback() {
        use crate::storage::store::StorageEngine;
        let engine = crate::storage::store::MemoryEngine::new();
        let k = KOID::from_bytes([0x81; 16]);
        let ev = |s: u64| EventRef {
            seq: s,
            kind: EventKind::Updated,
            commit_ts: s * 10,
        };
        let canonical_base = vec![ev(1)];

        // 1-2. Gen 1 append [2, 3].
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 1, &canonical_base, vec![ev(2), ev(3)])
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        // 3. Roll back gen 1.
        let rolled1 = {
            let mut ctx = HistoryMutationContext::new();
            let r = ctx
                .rollback_lossless(&engine, &k, 1, &canonical_base)
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
            r
        };
        // 4. Gen 2 reactivate with [4].
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 2, &rolled1, vec![ev(4)]).unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        // 5. Discard retained rollback vector.
        drop(rolled1);

        // 6. Reconstruct using ONLY the original canonical base [1].
        let rec = reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap();
        assert_eq!(rec, vec![ev(1), ev(2), ev(3), ev(4)]);

        // 7. Append [5] using a FRESH mutation context and the ORIGINAL canonical base [1].
        //    Also append [6] as a subsequent pending append in the same context using [1].
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 2, &canonical_base, vec![ev(5)])
                .unwrap();
            ctx.append(&engine, &k, 2, &canonical_base, vec![ev(6)])
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }

        // 8. Verify [1, 2, 3, 4, 5, 6] via dual reader.
        let rec_all = reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap();
        assert_eq!(rec_all, vec![ev(1), ev(2), ev(3), ev(4), ev(5), ev(6)]);

        // 9. Roll back and verify all events survive.
        let rolled2 = {
            let mut ctx = HistoryMutationContext::new();
            let r = ctx
                .rollback_lossless(&engine, &k, 2, &canonical_base)
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
            r
        };
        assert_eq!(rolled2, vec![ev(1), ev(2), ev(3), ev(4), ev(5), ev(6)]);
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap(),
            rolled2
        );
    }

    /// R8-02: Ordinary append over an existing `hb/` checkpoint does NOT rewrite `hb/`.
    /// Verified directly against the staged `WriteBatch` and `StagedHistoryMetrics`.
    #[test]
    fn r8_02_ordinary_append_suppresses_unchanged_checkpoint_rewrite() {
        use crate::storage::store::StorageEngine;
        let engine = crate::storage::store::MemoryEngine::new();
        let k = KOID::from_bytes([0x82; 16]);
        let ev = |s: u64| EventRef {
            seq: s,
            kind: EventKind::Updated,
            commit_ts: s * 10,
        };
        let canonical_base = vec![ev(1)];

        // Gen 1 -> rollback -> gen 2 (creates hb/<k>/2).
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 1, &canonical_base, vec![ev(2)])
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        let rolled1 = {
            let mut ctx = HistoryMutationContext::new();
            let r = ctx
                .rollback_lossless(&engine, &k, 1, &canonical_base)
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
            r
        };
        let reactivate_metrics = {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 2, &rolled1, vec![ev(3)]).unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            let m = ctx.finalize_with_retention(&mut b, false).unwrap();
            assert!(
                b.puts
                    .iter()
                    .any(|(key, _)| *key == encode_eh2_base_checkpoint_key(&k, 2)),
                "reactivation must persist hb/<k>/2"
            );
            engine.write_batch(&b).unwrap();
            m
        };
        assert!(reactivate_metrics.checkpoint_bytes > 0);
        assert!(reactivate_metrics.delta_bytes > 0);

        // Ordinary append on gen 2 MUST NOT emit hb/<k>/2 in batch.puts.
        let mut ctx = HistoryMutationContext::new();
        ctx.append(&engine, &k, 2, &canonical_base, vec![ev(4)])
            .unwrap();
        let mut b = crate::storage::store::WriteBatch::default();
        let append_metrics = ctx.finalize_with_retention(&mut b, false).unwrap();
        assert!(
            !b.puts
                .iter()
                .any(|(key, _)| *key == encode_eh2_base_checkpoint_key(&k, 2)),
            "ordinary append must not rewrite unchanged hb/ checkpoint"
        );
        assert_eq!(append_metrics.checkpoint_bytes, 0);
        assert!(append_metrics.delta_bytes > 0);
    }

    /// R8-03: Rolling back a committed generation and reactivating a newer generation inside
    /// one transaction retires old `hd/`/`hb/` when `retain_snapshots == false` and preserves
    /// them when `retain_snapshots == true`.
    #[test]
    fn r8_03_same_tx_committed_generation_retirement_and_retention() {
        use crate::storage::store::StorageEngine;
        let engine = crate::storage::store::MemoryEngine::new();
        let k = KOID::from_bytes([0x83; 16]);
        let ev = |s: u64| EventRef {
            seq: s,
            kind: EventKind::Updated,
            commit_ts: s * 10,
        };
        let canonical_base = vec![ev(1)];

        // Commit gen 1.
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 1, &canonical_base, vec![ev(2)])
                .unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }

        // Case A: retain_snapshots == true preserves hd/<k>/1 and hb/<k>/1.
        {
            let mut ctx = HistoryMutationContext::new();
            let rolled = ctx
                .rollback_lossless(&engine, &k, 1, &canonical_base)
                .unwrap();
            ctx.append(&engine, &k, 2, &rolled, vec![ev(3)]).unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            let m = ctx.finalize_with_retention(&mut b, true).unwrap();
            assert_eq!(m.retired_deletes, 0);
            assert!(!b.dels.contains(&encode_eh2_delta_key(&k, 1)));
            assert!(!b.dels.contains(&encode_eh2_base_checkpoint_key(&k, 1)));
        }

        // Case B: retain_snapshots == false emits deletes for old hd/<k>/1 and hb/<k>/1.
        {
            let mut ctx = HistoryMutationContext::new();
            let rolled = ctx
                .rollback_lossless(&engine, &k, 1, &canonical_base)
                .unwrap();
            ctx.append(&engine, &k, 2, &rolled, vec![ev(3)]).unwrap();
            let mut b = crate::storage::store::WriteBatch::default();
            let m = ctx.finalize_with_retention(&mut b, false).unwrap();
            assert_eq!(m.retired_deletes, 2);
            assert!(b.dels.contains(&encode_eh2_delta_key(&k, 1)));
            assert!(b.dels.contains(&encode_eh2_base_checkpoint_key(&k, 1)));
            engine.write_batch(&b).unwrap();
        }
        assert!(engine.get(&encode_eh2_delta_key(&k, 1)).unwrap().is_none());
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap(),
            vec![ev(1), ev(2), ev(3)]
        );
    }
}
