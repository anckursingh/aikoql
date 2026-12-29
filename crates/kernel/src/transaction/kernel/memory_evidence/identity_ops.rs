#![allow(dead_code)] // P0-3b transaction-local index coordinator; wired into live append path next.
//! P0-3b (LLD §1) — transaction-local owner-scoped memory identity & capacity accounting.
//!
//! Addresses all senior review findings on PR #120 (P0-01..P1-05):
//! - **P0-01:** `IdentityMutationContext` caches every touched capacity row for the
//!   duration of a batch/transaction, applies all inserts/deletes/replays against
//!   the cached state, and emits each capacity row once in `finalize()`.
//! - **P0-02:** `identity_prefix_for(class)` selects `me/` for `Evidence` and `mb/`
//!   for `Receipt` everywhere (insert, lookup, delete, verify).
//! - **P0-03:** Separate `ForwardIdentityValue` (`koid`, `digest`, `version`) and
//!   `ReverseContribution` (`class`, `version`, `charged_bytes`, `digest`, `scope`,
//!   `identity`) codecs so forward lookups directly resolve the canonical KOID.
//! - **P1-04:** Missing capacity rows start with `verified: false`; parity verification
//!   checks reverse `scope`, `class`, and orphan reverse entries in addition to digest,
//!   version, bytes, and KOID.
//! - **P1-05:** Duplicate inserts check existing forward state (idempotent replay when
//!   `(koid, digest)` match; explicit conflict error on digest/KOID mismatch).

use super::identity::{
    decode_capacity_value, encode_capacity_key, encode_capacity_value, encode_identity_key,
    encode_reverse_key, IdentityContribution, MemoryRecordClass, OwnerCapacity, ParityReport,
    PersistedOwnerScope, IDENTITY_FORMAT_V1, P_MEM_BATCH, P_MEM_EVENT,
};
use super::*;
use crate::storage::store::{StorageEngine, WriteBatch};
use std::collections::{BTreeMap, HashMap};

/// Select the forward index namespace strictly from `MemoryRecordClass` (P0-02).
pub fn identity_prefix_for(class: MemoryRecordClass) -> &'static [u8] {
    match class {
        MemoryRecordClass::Evidence => P_MEM_EVENT,
        MemoryRecordClass::Receipt => P_MEM_BATCH,
    }
}

/// Forward index value stored under `me/` or `mb/` so replay/lookup resolves the
/// canonical object directly without scanning reverse entries (P0-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForwardIdentityValue {
    pub koid: KOID,
    pub digest: [u8; 32],
    pub version: u64,
}

pub fn encode_forward_value(v: &ForwardIdentityValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 16 + 32 + 8);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(v.koid.as_bytes());
    out.extend_from_slice(&v.digest);
    out.extend_from_slice(&v.version.to_be_bytes());
    out
}

pub fn decode_forward_value(raw: &[u8]) -> KResult<ForwardIdentityValue> {
    if raw.len() != 1 + 16 + 32 + 8 {
        return Err(KError::Codec(
            "invalid length or trailing bytes in forward identity value".into(),
        ));
    }
    if raw[0] != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported forward identity format version {}",
            raw[0]
        )));
    }
    let mut k = [0u8; 16];
    k.copy_from_slice(&raw[1..17]);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&raw[17..49]);
    let version = u64::from_be_bytes(raw[49..57].try_into().unwrap());
    Ok(ForwardIdentityValue {
        koid: KOID(k),
        digest,
        version,
    })
}

/// Reverse index value stored under `mr/` for erasure and full parity validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReverseContribution {
    pub class: MemoryRecordClass,
    pub version: u64,
    pub charged_bytes: u64,
    pub digest: [u8; 32],
    pub scope: PersistedOwnerScope,
    pub identity: String,
}

pub fn encode_reverse_value(rc: &ReverseContribution) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 1 + 8 + 8 + 32 + 4 + 32 + 4 + rc.identity.len());
    out.push(IDENTITY_FORMAT_V1);
    out.push(rc.class as u8);
    out.extend_from_slice(&rc.version.to_be_bytes());
    out.extend_from_slice(&rc.charged_bytes.to_be_bytes());
    out.extend_from_slice(&rc.digest);
    out.extend_from_slice(&rc.scope.key_version.to_be_bytes());
    out.extend_from_slice(&rc.scope.owner_token);
    out.extend_from_slice(&(rc.identity.len() as u32).to_be_bytes());
    out.extend_from_slice(rc.identity.as_bytes());
    out
}

pub fn decode_reverse_value(raw: &[u8]) -> KResult<ReverseContribution> {
    if raw.len() < 1 + 1 + 8 + 8 + 32 + 4 + 32 + 4 {
        return Err(KError::Codec("truncated reverse contribution value".into()));
    }
    if raw[0] != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported reverse contribution format version {}",
            raw[0]
        )));
    }
    let class = match raw[1] {
        1 => MemoryRecordClass::Evidence,
        2 => MemoryRecordClass::Receipt,
        other => {
            return Err(KError::Codec(format!(
                "unknown memory record class {other}"
            )))
        }
    };
    let mut buf = &raw[2..];
    let version = u64::from_be_bytes(buf[..8].try_into().unwrap());
    let charged_bytes = u64::from_be_bytes(buf[8..16].try_into().unwrap());
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&buf[16..48]);
    let key_version = u32::from_be_bytes(buf[48..52].try_into().unwrap());
    let mut owner_token = [0u8; 32];
    owner_token.copy_from_slice(&buf[52..84]);
    let id_len = u32::from_be_bytes(buf[84..88].try_into().unwrap()) as usize;
    buf = &buf[88..];
    if buf.len() != id_len {
        return Err(KError::Codec(
            "invalid length or trailing bytes in reverse contribution value".into(),
        ));
    }
    let identity = std::str::from_utf8(buf)
        .map_err(|e| KError::Codec(format!("invalid utf8 in reverse contribution: {e}")))?
        .to_string();
    Ok(ReverseContribution {
        class,
        version,
        charged_bytes,
        digest,
        scope: PersistedOwnerScope {
            key_version,
            owner_token,
        },
        identity,
    })
}

/// Checked incremental capacity increment (never wraps silently on overflow).
pub fn checked_capacity_add(cur: OwnerCapacity, charged_bytes: u64) -> KResult<OwnerCapacity> {
    let count = cur
        .count
        .checked_add(1)
        .ok_or_else(|| KError::InvalidObject("owner capacity count overflow".into()))?;
    let encoded_bytes = cur
        .encoded_bytes
        .checked_add(charged_bytes)
        .ok_or_else(|| KError::InvalidObject("owner capacity byte counter overflow".into()))?;
    let revision = cur
        .revision
        .checked_add(1)
        .ok_or_else(|| KError::InvalidObject("owner capacity revision overflow".into()))?;
    Ok(OwnerCapacity {
        count,
        encoded_bytes,
        revision,
        verified: cur.verified,
    })
}

/// Checked incremental capacity decrement (never underflows silently).
pub fn checked_capacity_sub(cur: OwnerCapacity, charged_bytes: u64) -> KResult<OwnerCapacity> {
    let count = cur
        .count
        .checked_sub(1)
        .ok_or_else(|| KError::InvalidObject("owner capacity count underflow".into()))?;
    let encoded_bytes = cur
        .encoded_bytes
        .checked_sub(charged_bytes)
        .ok_or_else(|| KError::InvalidObject("owner capacity byte counter underflow".into()))?;
    let revision = cur
        .revision
        .checked_add(1)
        .ok_or_else(|| KError::InvalidObject("owner capacity revision overflow".into()))?;
    Ok(OwnerCapacity {
        count,
        encoded_bytes,
        revision,
        verified: cur.verified,
    })
}

#[derive(Clone, Debug)]
enum PendingOp<T> {
    Put(T),
    Delete,
}

/// Typed deletion contract distinguishing an intentionally absent identity from a known
/// canonical object whose derived index contribution is expected to exist (R3-02 / R4).
///
/// **Activation gate:** Shadow migration, live capacity accounting, and Storage V2 recovery
/// remain explicitly gated behind `IndexPhase` until verified end-to-end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteExpectation {
    /// Caller asserts the object is intentionally unindexed (e.g. repeated idempotent erase).
    /// Succeeds with `Ok(false)` **only** when both forward and reverse entries are absent.
    IntentionallyAbsent {
        scope: PersistedOwnerScope,
        class: MemoryRecordClass,
        identity: String,
    },
    /// Caller supplies the authoritative canonical contribution derived from the stored object.
    /// **Both** reverse and forward entries must exist and match exactly (missing both is an error).
    Indexed(ReverseContribution),
}

/// Transaction-local identity/capacity mutation buffer (P0-01, P0-02, P0-03, P1-05).
///
/// Loads each capacity key at most once, accumulates every insert/delete/replay in
/// memory with duplicate & conflict detection, and emits each modified row once in
/// `finalize()` so multiple writes in a single batch never overwrite each other.
pub struct IdentityMutationContext {
    generation: u64,
    capacities: BTreeMap<Vec<u8>, OwnerCapacity>,
    pending_forward: BTreeMap<Vec<u8>, PendingOp<ForwardIdentityValue>>,
    pending_reverse: BTreeMap<Vec<u8>, PendingOp<ReverseContribution>>,
}

impl IdentityMutationContext {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            capacities: BTreeMap::new(),
            pending_forward: BTreeMap::new(),
            pending_reverse: BTreeMap::new(),
        }
    }

    fn load_capacity(
        &mut self,
        engine: &dyn StorageEngine,
        cap_key: &[u8],
    ) -> KResult<OwnerCapacity> {
        if let Some(cached) = self.capacities.get(cap_key) {
            return Ok(*cached);
        }
        // P1-04: missing capacity rows start unverified (`verified: false`).
        let loaded = match engine.get(cap_key)? {
            Some(raw) => decode_capacity_value(&raw)?,
            None => OwnerCapacity {
                verified: false,
                ..Default::default()
            },
        };
        self.capacities.insert(cap_key.to_vec(), loaded);
        Ok(loaded)
    }

    fn current_forward(
        &self,
        engine: &dyn StorageEngine,
        fwd_key: &[u8],
    ) -> KResult<Option<ForwardIdentityValue>> {
        if let Some(pending) = self.pending_forward.get(fwd_key) {
            return Ok(match pending {
                PendingOp::Put(v) => Some(*v),
                PendingOp::Delete => None,
            });
        }
        match engine.get(fwd_key)? {
            Some(raw) => Ok(Some(decode_forward_value(&raw)?)),
            None => Ok(None),
        }
    }

    fn current_reverse(
        &self,
        engine: &dyn StorageEngine,
        rev_key: &[u8],
    ) -> KResult<Option<ReverseContribution>> {
        if let Some(pending) = self.pending_reverse.get(rev_key) {
            return Ok(match pending {
                PendingOp::Put(v) => Some(v.clone()),
                PendingOp::Delete => None,
            });
        }
        match engine.get(rev_key)? {
            Some(raw) => Ok(Some(decode_reverse_value(&raw)?)),
            None => Ok(None),
        }
    }

    /// Stage an insert with complete forward+reverse replay validation (P1-05 / R2-01).
    /// Returns `Ok(true)` if newly added, `Ok(false)` on verified idempotent replay.
    /// Returns `Err` if forward/reverse derived state is missing or inconsistent.
    pub fn put(
        &mut self,
        engine: &dyn StorageEngine,
        koid: &KOID,
        rc: ReverseContribution,
    ) -> KResult<bool> {
        let fwd_key = encode_identity_key(
            identity_prefix_for(rc.class),
            self.generation,
            &rc.scope,
            &rc.identity,
        );
        let rev_key = encode_reverse_key(self.generation, koid);
        if let Some(existing) = self.current_forward(engine, &fwd_key)? {
            if existing.koid != *koid
                || existing.digest != rc.digest
                || existing.version != rc.version
            {
                return Err(KError::InvalidObject(format!(
                    "conflicting memory identity '{}' in class {:?}",
                    rc.identity, rc.class
                )));
            }
            // R2-01: verify reverse entry exists and matches every contribution attribute
            // before accepting this operation as an idempotent replay.
            let Some(rev) = self.current_reverse(engine, &rev_key)? else {
                return Err(KError::InvalidObject(format!(
                    "inconsistent derived state on replay: missing reverse entry for identity '{}'",
                    rc.identity
                )));
            };
            if rev != rc {
                return Err(KError::InvalidObject(format!(
                    "inconsistent derived state on replay: reverse mismatch for identity '{}'",
                    rc.identity
                )));
            }
            return Ok(false);
        }

        if self.current_reverse(engine, &rev_key)?.is_some() {
            return Err(KError::InvalidObject(
                "KOID is already indexed under a memory identity".into(),
            ));
        }

        let cap_key = encode_capacity_key(self.generation, &rc.scope, rc.class);
        let cur = self.load_capacity(engine, &cap_key)?;
        let next = checked_capacity_add(cur, rc.charged_bytes)?;
        self.capacities.insert(cap_key, next);

        self.pending_forward.insert(
            fwd_key,
            PendingOp::Put(ForwardIdentityValue {
                koid: *koid,
                digest: rc.digest,
                version: rc.version,
            }),
        );
        self.pending_reverse.insert(rev_key, PendingOp::Put(rc));
        Ok(true)
    }

    /// Stage a deletion after validating bidirectional forward+reverse ownership (R2-02).
    /// Returns `Ok(true)` if deleted, `Ok(false)` if not indexed.
    /// On validation error, leaves `capacities`, `pending_forward`, and `pending_reverse` unchanged.
    pub fn delete(&mut self, engine: &dyn StorageEngine, koid: &KOID) -> KResult<bool> {
        let rev_key = encode_reverse_key(self.generation, koid);
        let Some(rc) = self.current_reverse(engine, &rev_key)? else {
            return Ok(false);
        };
        let fwd_key = encode_identity_key(
            identity_prefix_for(rc.class),
            self.generation,
            &rc.scope,
            &rc.identity,
        );
        // R2-02: ensure the forward entry exists and actually points back to this KOID/digest/version.
        let Some(fwd) = self.current_forward(engine, &fwd_key)? else {
            return Err(KError::InvalidObject(format!(
                "inconsistent derived state on delete: missing forward entry for identity '{}'",
                rc.identity
            )));
        };
        if fwd.koid != *koid || fwd.digest != rc.digest || fwd.version != rc.version {
            return Err(KError::InvalidObject(format!(
                "inconsistent derived state on delete: forward ownership mismatch for identity '{}'",
                rc.identity
            )));
        }

        let cap_key = encode_capacity_key(self.generation, &rc.scope, rc.class);
        // Read capacity without inserting into `self.capacities` until decrement succeeds.
        let cur = match self.capacities.get(&cap_key).copied() {
            Some(c) => c,
            None => match engine.get(&cap_key)? {
                Some(raw) => decode_capacity_value(&raw)?,
                None => {
                    return Err(KError::InvalidObject(
                        "inconsistent derived state on delete: missing owner capacity row".into(),
                    ))
                }
            },
        };
        let next = checked_capacity_sub(cur, rc.charged_bytes)?;

        // All validation passed; now apply pending mutations together.
        self.capacities.insert(cap_key, next);
        self.pending_forward.insert(fwd_key, PendingOp::Delete);
        self.pending_reverse.insert(rev_key, PendingOp::Delete);
        Ok(true)
    }

    /// Authoritative canonical-backed deletion enforcing **R3-01** and **R3-02**:
    /// - **R3-01:** Rejects any mismatch between stored reverse `charged_bytes` (or any other
    ///   contribution field) and the canonical `expected` record **before** decrementing capacity,
    ///   even when the subtraction would not underflow.
    /// - **R3-02:** When the reverse entry is missing, checks the forward entry derived from
    ///   `expected`: if the forward entry still exists, returns an explicit error instead of
    ///   silently leaving an orphan mapping; only when **both** are absent returns `Ok(false)`.
    ///
    /// Prefer `delete_with_expectation(..., DeleteExpectation::Indexed(...))` when deleting a
    /// known canonical object that **must** have both forward and reverse index entries.
    pub fn delete_verified(
        &mut self,
        engine: &dyn StorageEngine,
        koid: &KOID,
        expected: &ReverseContribution,
    ) -> KResult<bool> {
        let rev_key = encode_reverse_key(self.generation, koid);
        let fwd_key = encode_identity_key(
            identity_prefix_for(expected.class),
            self.generation,
            &expected.scope,
            &expected.identity,
        );
        let Some(rc) = self.current_reverse(engine, &rev_key)? else {
            if self.current_forward(engine, &fwd_key)?.is_some() {
                return Err(KError::InvalidObject(format!(
                    "inconsistent derived state on delete: missing expected reverse entry for identity '{}'",
                    expected.identity
                )));
            }
            return Ok(false);
        };
        self.delete_checked_pair(engine, koid, rev_key, fwd_key, rc, expected)
    }

    /// Strict typed deletion contract (R3-02 / R4):
    /// - `IntentionallyAbsent`: returns `Ok(false)` ONLY if both forward and reverse are absent.
    /// - `Indexed(expected)`: requires BOTH forward and reverse entries to exist and match
    ///   `expected` (missing both for a known indexed object is an error).
    pub fn delete_with_expectation(
        &mut self,
        engine: &dyn StorageEngine,
        koid: &KOID,
        expectation: &DeleteExpectation,
    ) -> KResult<bool> {
        match expectation {
            DeleteExpectation::IntentionallyAbsent {
                scope,
                class,
                identity,
            } => {
                let rev_key = encode_reverse_key(self.generation, koid);
                let fwd_key = encode_identity_key(
                    identity_prefix_for(*class),
                    self.generation,
                    scope,
                    identity,
                );
                if self.current_reverse(engine, &rev_key)?.is_some()
                    || self.current_forward(engine, &fwd_key)?.is_some()
                {
                    return Err(KError::InvalidObject(format!(
                        "unexpected derived index entry for IntentionallyAbsent identity '{identity}'"
                    )));
                }
                Ok(false)
            }
            DeleteExpectation::Indexed(expected) => {
                let rev_key = encode_reverse_key(self.generation, koid);
                let fwd_key = encode_identity_key(
                    identity_prefix_for(expected.class),
                    self.generation,
                    &expected.scope,
                    &expected.identity,
                );
                let Some(rc) = self.current_reverse(engine, &rev_key)? else {
                    return Err(KError::InvalidObject(format!(
                        "inconsistent derived state on delete: missing expected reverse entry for known indexed identity '{}'",
                        expected.identity
                    )));
                };
                self.delete_checked_pair(engine, koid, rev_key, fwd_key, rc, expected)
            }
        }
    }

    fn delete_checked_pair(
        &mut self,
        engine: &dyn StorageEngine,
        koid: &KOID,
        rev_key: Vec<u8>,
        fwd_key: Vec<u8>,
        rc: ReverseContribution,
        expected: &ReverseContribution,
    ) -> KResult<bool> {
        // R3-01: validate charged_bytes and full contribution integrity before any decrement.
        if rc.charged_bytes != expected.charged_bytes {
            return Err(KError::InvalidObject(format!(
                "inconsistent derived state on delete: charged_bytes mismatch for identity '{}' (stored {}, expected {})",
                expected.identity, rc.charged_bytes, expected.charged_bytes
            )));
        }
        if rc != *expected {
            return Err(KError::InvalidObject(format!(
                "inconsistent derived state on delete: reverse contribution mismatch for identity '{}'",
                expected.identity
            )));
        }
        let Some(fwd) = self.current_forward(engine, &fwd_key)? else {
            return Err(KError::InvalidObject(format!(
                "inconsistent derived state on delete: missing forward entry for identity '{}'",
                expected.identity
            )));
        };
        if fwd.koid != *koid || fwd.digest != rc.digest || fwd.version != rc.version {
            return Err(KError::InvalidObject(format!(
                "inconsistent derived state on delete: forward ownership mismatch for identity '{}'",
                expected.identity
            )));
        }

        let cap_key = encode_capacity_key(self.generation, &rc.scope, rc.class);
        let cur = match self.capacities.get(&cap_key).copied() {
            Some(c) => c,
            None => match engine.get(&cap_key)? {
                Some(raw) => decode_capacity_value(&raw)?,
                None => {
                    return Err(KError::InvalidObject(
                        "inconsistent derived state on delete: missing owner capacity row".into(),
                    ))
                }
            },
        };
        let next = checked_capacity_sub(cur, rc.charged_bytes)?;

        self.capacities.insert(cap_key, next);
        self.pending_forward.insert(fwd_key, PendingOp::Delete);
        self.pending_reverse.insert(rev_key, PendingOp::Delete);
        Ok(true)
    }

    /// Emit every net forward, reverse, and capacity mutation once into `batch`.
    pub fn finalize(self, batch: &mut WriteBatch) {
        for (k, op) in self.pending_forward {
            match op {
                PendingOp::Put(v) => batch.puts.push((k, encode_forward_value(&v))),
                PendingOp::Delete => batch.dels.push(k),
            }
        }
        for (k, op) in self.pending_reverse {
            match op {
                PendingOp::Put(v) => batch.puts.push((k, encode_reverse_value(&v))),
                PendingOp::Delete => batch.dels.push(k),
            }
        }
        for (k, cap) in self.capacities {
            batch.puts.push((k, encode_capacity_value(&cap)));
        }
    }

    /// Read the pending/cached capacity value (for tests & pre-commit inspection).
    pub fn cached_capacity(
        &self,
        scope: &PersistedOwnerScope,
        class: MemoryRecordClass,
    ) -> Option<OwnerCapacity> {
        let key = encode_capacity_key(self.generation, scope, class);
        self.capacities.get(&key).copied()
    }
}

/// Checked differential parity verifier validating canonical, forward, and reverse
/// rows including `scope`, `class`, and orphan reverse entries (P1-04).
pub fn compare_owner_inventory_with_reverse(
    expected_scope: &PersistedOwnerScope,
    expected_class: MemoryRecordClass,
    canonical: &HashMap<String, IdentityContribution>,
    indexed: &HashMap<String, IdentityContribution>,
    reverse_by_koid: &HashMap<KOID, ReverseContribution>,
) -> KResult<ParityReport> {
    let mut canonical_bytes: u64 = 0;
    for c in canonical.values() {
        canonical_bytes = canonical_bytes
            .checked_add(c.charged_bytes)
            .ok_or_else(|| KError::InvalidObject("canonical byte sum overflow".into()))?;
    }
    let mut indexed_bytes: u64 = 0;
    for i in indexed.values() {
        indexed_bytes = indexed_bytes
            .checked_add(i.charged_bytes)
            .ok_or_else(|| KError::InvalidObject("indexed byte sum overflow".into()))?;
    }

    let mut report = ParityReport {
        canonical_count: canonical.len() as u64,
        indexed_count: indexed.len() as u64,
        canonical_bytes,
        indexed_bytes,
        ..Default::default()
    };

    let mut seen_reverse_koids = std::collections::BTreeSet::new();
    for (id, c) in canonical {
        match indexed.get(id) {
            None => report.missing_identities += 1,
            Some(i) => {
                if i.digest != c.digest {
                    report.mismatched_digests += 1;
                }
                if i.charged_bytes != c.charged_bytes {
                    report.mismatched_record_bytes += 1;
                }
                if i.version != c.version {
                    report.mismatched_versions += 1;
                }
                if i.koid != c.koid {
                    report.mismatched_koids += 1;
                }
                match reverse_by_koid.get(&i.koid) {
                    None => report.missing_reverse_entries += 1,
                    Some(rc) => {
                        seen_reverse_koids.insert(i.koid);
                        if rc.identity != *id
                            || rc.scope != *expected_scope
                            || rc.class != expected_class
                        {
                            report.mismatched_koids += 1;
                        }
                        if rc.version != c.version {
                            report.mismatched_versions += 1;
                        }
                        if rc.charged_bytes != c.charged_bytes {
                            report.mismatched_record_bytes += 1;
                        }
                        if rc.digest != c.digest {
                            report.mismatched_digests += 1;
                        }
                    }
                }
            }
        }
    }
    for id in indexed.keys() {
        if !canonical.contains_key(id) {
            report.orphan_identities += 1;
        }
    }
    for koid in reverse_by_koid.keys() {
        if !seen_reverse_koids.contains(koid) {
            report.orphan_identities += 1;
        }
    }
    Ok(report)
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

    fn rev(
        scope: PersistedOwnerScope,
        class: MemoryRecordClass,
        id: &str,
        bytes: u64,
        digest: u8,
    ) -> ReverseContribution {
        ReverseContribution {
            class,
            version: 1,
            charged_bytes: bytes,
            digest: [digest; 32],
            scope,
            identity: id.into(),
        }
    }

    #[test]
    fn t01_thousand_inserts_in_one_batch_accumulate_exact_capacity() {
        let engine = MemoryEngine::new();
        let s = scope(0x01);
        let mut ctx = IdentityMutationContext::new(1);
        let mut expected_bytes = 0u64;
        for i in 1u128..=1_000 {
            let bytes = 100 + (i as u64 % 7);
            expected_bytes += bytes;
            let added = ctx
                .put(
                    &engine,
                    &KOID(i.to_be_bytes()),
                    rev(
                        s,
                        MemoryRecordClass::Evidence,
                        &format!("ev-{i}"),
                        bytes,
                        (i % 251) as u8,
                    ),
                )
                .unwrap();
            assert!(added);
        }
        let mut batch = WriteBatch::default();
        ctx.finalize(&mut batch);
        engine.write_batch(&batch).unwrap();

        let cap = decode_capacity_value(
            &engine
                .get(&encode_capacity_key(1, &s, MemoryRecordClass::Evidence))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cap.count, 1_000);
        assert_eq!(cap.encoded_bytes, expected_bytes);
        assert!(
            !cap.verified,
            "new capacity row must not self-certify verified=true"
        );

        // Forward index resolves KOID directly (P0-03).
        let fwd_key = encode_identity_key(P_MEM_EVENT, 1, &s, "ev-42");
        let fwd = decode_forward_value(&engine.get(&fwd_key).unwrap().unwrap()).unwrap();
        assert_eq!(fwd.koid, KOID(42u128.to_be_bytes()));
    }

    #[test]
    fn t02_t03_multiple_deletes_and_mixed_batch_stay_exact() {
        let engine = MemoryEngine::new();
        let s = scope(0x02);
        let k1 = KOID(1u128.to_be_bytes());
        let k2 = KOID(2u128.to_be_bytes());
        let k3 = KOID(3u128.to_be_bytes());

        // Insert A(100), B(200), C(300) -> 3, 600.
        let mut ctx = IdentityMutationContext::new(1);
        ctx.put(
            &engine,
            &k1,
            rev(s, MemoryRecordClass::Evidence, "a", 100, 1),
        )
        .unwrap();
        ctx.put(
            &engine,
            &k2,
            rev(s, MemoryRecordClass::Evidence, "b", 200, 2),
        )
        .unwrap();
        ctx.put(
            &engine,
            &k3,
            rev(s, MemoryRecordClass::Evidence, "c", 300, 3),
        )
        .unwrap();
        let mut b1 = WriteBatch::default();
        ctx.finalize(&mut b1);
        engine.write_batch(&b1).unwrap();

        // T02/T03: delete A, delete B, replay C, insert D(50) in ONE batch -> 2, 350.
        let k4 = KOID(4u128.to_be_bytes());
        let mut ctx2 = IdentityMutationContext::new(1);
        assert!(ctx2.delete(&engine, &k1).unwrap());
        assert!(ctx2.delete(&engine, &k2).unwrap());
        assert!(!ctx2
            .put(
                &engine,
                &k3,
                rev(s, MemoryRecordClass::Evidence, "c", 300, 3)
            )
            .unwrap());
        assert!(ctx2
            .put(
                &engine,
                &k4,
                rev(s, MemoryRecordClass::Evidence, "d", 50, 4)
            )
            .unwrap());
        let mut b2 = WriteBatch::default();
        ctx2.finalize(&mut b2);
        engine.write_batch(&b2).unwrap();

        let cap = decode_capacity_value(
            &engine
                .get(&encode_capacity_key(1, &s, MemoryRecordClass::Evidence))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cap.count, 2);
        assert_eq!(cap.encoded_bytes, 350);
    }

    #[test]
    fn t04_t05_identical_event_and_batch_identities_do_not_collide_and_conflicts_fail() {
        let engine = MemoryEngine::new();
        let s = scope(0x04);
        let ke = KOID(10u128.to_be_bytes());
        let kb = KOID(20u128.to_be_bytes());

        let mut ctx = IdentityMutationContext::new(1);
        assert!(ctx
            .put(
                &engine,
                &ke,
                rev(s, MemoryRecordClass::Evidence, "same-id", 100, 1)
            )
            .unwrap());
        assert!(ctx
            .put(
                &engine,
                &kb,
                rev(s, MemoryRecordClass::Receipt, "same-id", 40, 2)
            )
            .unwrap());
        // T05: conflicting digest for same identity must fail loudly.
        assert!(ctx
            .put(
                &engine,
                &ke,
                rev(s, MemoryRecordClass::Evidence, "same-id", 100, 9)
            )
            .is_err());

        let mut batch = WriteBatch::default();
        ctx.finalize(&mut batch);
        engine.write_batch(&batch).unwrap();

        assert!(engine
            .get(&encode_identity_key(P_MEM_EVENT, 1, &s, "same-id"))
            .unwrap()
            .is_some());
        assert!(engine
            .get(&encode_identity_key(P_MEM_BATCH, 1, &s, "same-id"))
            .unwrap()
            .is_some());

        // Deleting event must leave receipt untouched.
        let mut del = IdentityMutationContext::new(1);
        assert!(del.delete(&engine, &ke).unwrap());
        let mut b2 = WriteBatch::default();
        del.finalize(&mut b2);
        engine.write_batch(&b2).unwrap();

        assert!(engine
            .get(&encode_identity_key(P_MEM_EVENT, 1, &s, "same-id"))
            .unwrap()
            .is_none());
        assert!(engine
            .get(&encode_identity_key(P_MEM_BATCH, 1, &s, "same-id"))
            .unwrap()
            .is_some());
    }

    #[test]
    fn t06_parity_rejects_wrong_reverse_scope_class_and_orphan_reverse() {
        let s_good = scope(0xAA);
        let s_bad = scope(0xBB);
        let koid = KOID(7u128.to_be_bytes());
        let c = IdentityContribution {
            koid,
            version: 1,
            digest: [0x11; 32],
            charged_bytes: 120,
            has_reverse: true,
        };
        let mut canonical = HashMap::new();
        canonical.insert("ev-7".into(), c);
        let indexed = canonical.clone();

        let mut wrong_scope = HashMap::new();
        wrong_scope.insert(
            koid,
            rev(s_bad, MemoryRecordClass::Evidence, "ev-7", 120, 0x11),
        );
        assert!(!compare_owner_inventory_with_reverse(
            &s_good,
            MemoryRecordClass::Evidence,
            &canonical,
            &indexed,
            &wrong_scope
        )
        .unwrap()
        .is_clean());

        let mut wrong_class = HashMap::new();
        wrong_class.insert(
            koid,
            rev(s_good, MemoryRecordClass::Receipt, "ev-7", 120, 0x11),
        );
        assert!(!compare_owner_inventory_with_reverse(
            &s_good,
            MemoryRecordClass::Evidence,
            &canonical,
            &indexed,
            &wrong_class
        )
        .unwrap()
        .is_clean());

        let mut with_orphan = HashMap::new();
        with_orphan.insert(
            koid,
            rev(s_good, MemoryRecordClass::Evidence, "ev-7", 120, 0x11),
        );
        with_orphan.insert(
            KOID(99u128.to_be_bytes()),
            rev(s_good, MemoryRecordClass::Evidence, "orphan", 50, 0x22),
        );
        let r = compare_owner_inventory_with_reverse(
            &s_good,
            MemoryRecordClass::Evidence,
            &canonical,
            &indexed,
            &with_orphan,
        )
        .unwrap();
        assert!(!r.is_clean());
        assert_eq!(r.orphan_identities, 1);
    }

    #[test]
    fn forward_and_reverse_codecs_reject_corruption_and_overflow() {
        let f = ForwardIdentityValue {
            koid: KOID(5u128.to_be_bytes()),
            digest: [0xCC; 32],
            version: 3,
        };
        let mut ef = encode_forward_value(&f);
        assert_eq!(decode_forward_value(&ef).unwrap(), f);
        ef.push(0);
        assert!(decode_forward_value(&ef).is_err());

        assert!(checked_capacity_add(
            OwnerCapacity {
                count: u64::MAX,
                encoded_bytes: 0,
                revision: 0,
                verified: false,
            },
            1
        )
        .is_err());
        assert!(checked_capacity_sub(OwnerCapacity::default(), 1).is_err());
    }

    #[test]
    fn r2_01_replay_rejects_missing_or_mismatched_reverse_entry() {
        let engine = MemoryEngine::new();
        let s = scope(0x51);
        let koid = KOID(101u128.to_be_bytes());
        let rc = rev(s, MemoryRecordClass::Evidence, "ev-replay", 200, 0x77);

        let mut ctx = IdentityMutationContext::new(1);
        assert!(ctx.put(&engine, &koid, rc.clone()).unwrap());
        let mut b = WriteBatch::default();
        ctx.finalize(&mut b);
        engine.write_batch(&b).unwrap();

        // Tamper: delete the reverse entry while leaving forward entry intact.
        let mut tamper = WriteBatch::default();
        tamper.dels.push(encode_reverse_key(1, &koid));
        engine.write_batch(&tamper).unwrap();

        let mut replay = IdentityMutationContext::new(1);
        let err = replay
            .put(&engine, &koid, rc.clone())
            .expect_err("missing reverse entry on replay must fail loudly");
        assert!(matches!(err, KError::InvalidObject(ref m) if m.contains("missing reverse")));

        // Tamper: write a reverse entry with mismatched charged_bytes.
        let mut bad_rev = rc.clone();
        bad_rev.charged_bytes = 999;
        let mut tamper2 = WriteBatch::default();
        tamper2
            .puts
            .push((encode_reverse_key(1, &koid), encode_reverse_value(&bad_rev)));
        engine.write_batch(&tamper2).unwrap();

        let err2 = replay
            .put(&engine, &koid, rc)
            .expect_err("mismatched reverse entry on replay must fail loudly");
        assert!(matches!(err2, KError::InvalidObject(ref m) if m.contains("reverse mismatch")));
    }

    #[test]
    fn r2_02_corrupt_reverse_cannot_delete_another_object_or_mutate_pending_state() {
        let engine = MemoryEngine::new();
        let s = scope(0x61);
        let k_victim = KOID(1u128.to_be_bytes());
        let k_corrupt = KOID(2u128.to_be_bytes());

        let mut setup = IdentityMutationContext::new(1);
        setup
            .put(
                &engine,
                &k_victim,
                rev(s, MemoryRecordClass::Evidence, "victim-id", 100, 1),
            )
            .unwrap();
        let mut b = WriteBatch::default();
        setup.finalize(&mut b);
        engine.write_batch(&b).unwrap();

        // Inject a corrupted reverse row for k_corrupt pointing at victim-id.
        let mut tamper = WriteBatch::default();
        tamper.puts.push((
            encode_reverse_key(1, &k_corrupt),
            encode_reverse_value(&rev(s, MemoryRecordClass::Evidence, "victim-id", 100, 1)),
        ));
        engine.write_batch(&tamper).unwrap();

        let mut ctx = IdentityMutationContext::new(1);
        let err = ctx
            .delete(&engine, &k_corrupt)
            .expect_err("corrupted reverse must not delete victim forward entry");
        assert!(matches!(err, KError::InvalidObject(ref m) if m.contains("ownership mismatch")));
        // Pending state must remain completely untouched after failed validation.
        assert!(ctx
            .cached_capacity(&s, MemoryRecordClass::Evidence)
            .is_none());
        assert!(engine
            .get(&encode_identity_key(P_MEM_EVENT, 1, &s, "victim-id"))
            .unwrap()
            .is_some());
    }

    #[test]
    fn r2_03_concurrent_serialized_mutation_contexts_preserve_exact_capacity() {
        let engine = Arc::new(MemoryEngine::new());
        let commit_lock = Arc::new(std::sync::Mutex::new(()));
        let s = scope(0x71);

        let handles: Vec<_> = (0u128..8)
            .map(|t| {
                let engine = Arc::clone(&engine);
                let commit_lock = Arc::clone(&commit_lock);
                std::thread::spawn(move || {
                    let _guard = commit_lock.lock().unwrap();
                    let mut ctx = IdentityMutationContext::new(1);
                    for i in 0u128..25 {
                        let id = t * 100 + i + 1;
                        let added = ctx
                            .put(
                                engine.as_ref(),
                                &KOID(id.to_be_bytes()),
                                rev(s, MemoryRecordClass::Evidence, &format!("ev-{id}"), 64, 1),
                            )
                            .unwrap();
                        assert!(added);
                    }
                    let mut batch = WriteBatch::default();
                    ctx.finalize(&mut batch);
                    engine.write_batch(&batch).unwrap();
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        let cap = decode_capacity_value(
            &engine
                .get(&encode_capacity_key(1, &s, MemoryRecordClass::Evidence))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cap.count, 200);
        assert_eq!(cap.encoded_bytes, 200 * 64);
    }

    /// R3-01: Two records of 100 bytes each (total = 200). Corrupt record 1's reverse
    /// `charged_bytes` to 50 so `200 - 50 = 150` is arithmetically valid. `delete_verified`
    /// MUST reject the mismatch instead of silently drifting owner capacity.
    #[test]
    fn r3_01_corrupted_charged_bytes_rejected_even_when_subtraction_valid() {
        let engine = MemoryEngine::new();
        let s = scope(0x81);
        let k1 = KOID(1u128.to_be_bytes());
        let k2 = KOID(2u128.to_be_bytes());
        let rc1 = rev(s, MemoryRecordClass::Evidence, "ev-1", 100, 0xA1);
        let rc2 = rev(s, MemoryRecordClass::Evidence, "ev-2", 100, 0xA2);

        let mut setup = IdentityMutationContext::new(1);
        setup.put(&engine, &k1, rc1.clone()).unwrap();
        setup.put(&engine, &k2, rc2).unwrap();
        let mut b = WriteBatch::default();
        setup.finalize(&mut b);
        engine.write_batch(&b).unwrap();

        // Corrupt record 1's reverse charged_bytes to 50 (200 - 50 = 150 would NOT underflow!).
        let mut corrupted = rc1.clone();
        corrupted.charged_bytes = 50;
        let mut tamper = WriteBatch::default();
        tamper
            .puts
            .push((encode_reverse_key(1, &k1), encode_reverse_value(&corrupted)));
        engine.write_batch(&tamper).unwrap();

        let mut del = IdentityMutationContext::new(1);
        let err = del
            .delete_verified(&engine, &k1, &rc1)
            .expect_err("corrupted charged_bytes must be rejected even without underflow");
        assert!(
            matches!(err, KError::InvalidObject(ref m) if m.contains("charged_bytes mismatch"))
        );
        // Pending state untouched and committed capacity remains 200 (zero silent drift).
        assert!(del
            .cached_capacity(&s, MemoryRecordClass::Evidence)
            .is_none());
        let cap = decode_capacity_value(
            &engine
                .get(&encode_capacity_key(1, &s, MemoryRecordClass::Evidence))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cap.count, 2);
        assert_eq!(cap.encoded_bytes, 200);
    }

    /// R3-02: Missing reverse entry with a live forward mapping MUST error loudly (never
    /// silently leave an orphan forward entry); only when BOTH are absent is it an idempotent
    /// no-op returning `Ok(false)`.
    #[test]
    fn r3_02_missing_reverse_with_live_forward_errors_while_both_absent_is_idempotent() {
        let engine = MemoryEngine::new();
        let s = scope(0x91);
        let k1 = KOID(10u128.to_be_bytes());
        let rc1 = rev(s, MemoryRecordClass::Evidence, "ev-orphan", 128, 0xB1);

        let mut setup = IdentityMutationContext::new(1);
        setup.put(&engine, &k1, rc1.clone()).unwrap();
        let mut b = WriteBatch::default();
        setup.finalize(&mut b);
        engine.write_batch(&b).unwrap();

        // Remove ONLY the reverse entry while forward entry stays live.
        let mut tamper = WriteBatch::default();
        tamper.dels.push(encode_reverse_key(1, &k1));
        engine.write_batch(&tamper).unwrap();

        let mut del = IdentityMutationContext::new(1);
        let err = del
            .delete_verified(&engine, &k1, &rc1)
            .expect_err("missing expected reverse with live forward entry must fail loudly");
        assert!(
            matches!(err, KError::InvalidObject(ref m) if m.contains("missing expected reverse"))
        );

        // Now remove the forward entry too -> legitimate idempotent deletion returns Ok(false).
        let mut clear_fwd = WriteBatch::default();
        clear_fwd
            .dels
            .push(encode_identity_key(P_MEM_EVENT, 1, &s, "ev-orphan"));
        engine.write_batch(&clear_fwd).unwrap();

        let mut del2 = IdentityMutationContext::new(1);
        assert!(!del2.delete_verified(&engine, &k1, &rc1).unwrap());
    }

    /// R4 / R3-02: Missing BOTH forward and reverse records for a known indexed object MUST fail
    /// loudly under `DeleteExpectation::Indexed`. `IntentionallyAbsent` succeeds with `Ok(false)`
    /// only when both are absent and rejects any stray entry.
    #[test]
    fn r4_delete_expectation_distinguishes_absent_vs_missing_indexed_pair() {
        let engine = MemoryEngine::new();
        let s = scope(0xA4);
        let k_missing = KOID(50u128.to_be_bytes());
        let rc_expected = rev(s, MemoryRecordClass::Evidence, "known-ev", 128, 0xD1);

        // Both forward and reverse are absent:
        // - Indexed -> ERROR (cannot silently treat missing contribution as clean delete).
        let mut ctx = IdentityMutationContext::new(1);
        let err = ctx
            .delete_with_expectation(
                &engine,
                &k_missing,
                &DeleteExpectation::Indexed(rc_expected.clone()),
            )
            .expect_err("missing both forward and reverse for known indexed object must fail");
        assert!(
            matches!(err, KError::InvalidObject(ref m) if m.contains("known indexed identity"))
        );

        // - IntentionallyAbsent -> Ok(false).
        assert!(!ctx
            .delete_with_expectation(
                &engine,
                &k_missing,
                &DeleteExpectation::IntentionallyAbsent {
                    scope: s,
                    class: MemoryRecordClass::Evidence,
                    identity: "known-ev".into(),
                },
            )
            .unwrap());

        // Now insert a real entry and assert IntentionallyAbsent REJECTS it.
        ctx.put(&engine, &k_missing, rc_expected.clone()).unwrap();
        let mut b = WriteBatch::default();
        ctx.finalize(&mut b);
        engine.write_batch(&b).unwrap();

        let mut ctx2 = IdentityMutationContext::new(1);
        assert!(ctx2
            .delete_with_expectation(
                &engine,
                &k_missing,
                &DeleteExpectation::IntentionallyAbsent {
                    scope: s,
                    class: MemoryRecordClass::Evidence,
                    identity: "known-ev".into(),
                },
            )
            .is_err());
    }
}
