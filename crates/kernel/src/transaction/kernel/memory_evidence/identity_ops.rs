#![allow(dead_code)] // P0-3b phase-b index operations; wired into live append path behind IndexPhase gate next.
//! P0-3b (LLD §1) — checked capacity accounting, reverse-entry content codec,
//! and atomic `WriteBatch` hooks for `me/`, `mb/`, `mc/`, and `mr/`.
//!
//! Directly addresses the #116 Phase-B review recommendations:
//! - Checked `u64` accumulation for migration and incremental capacity updates.
//! - Full `mr/` reverse-entry value codec so parity/erasure validates contents,
//!   not only key presence.
//! - Single-`WriteBatch` staging hooks so canonical and derived writes commit
//!   atomically on the storage engine.

use super::identity::{
    decode_capacity_value, encode_capacity_key, encode_capacity_value, encode_identity_key,
    encode_reverse_key, IdentityContribution, MemoryRecordClass, OwnerCapacity, ParityReport,
    PersistedOwnerScope, IDENTITY_FORMAT_V1, P_MEM_EVENT,
};
use super::*;
use crate::storage::store::{StorageEngine, WriteBatch};
use std::collections::HashMap;

/// Value stored under `mr/` so erasure and shadow parity can validate the exact
/// contribution bytes/version/digest/identity instead of only key presence.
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
    let fmt = raw[0];
    if fmt != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported reverse contribution format version {fmt}"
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

/// Checked differential parity verifier validating both identity rows AND
/// decoded `mr/` reverse-entry contents.
pub fn compare_owner_inventory_with_reverse(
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
                        if rc.identity != *id {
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
    Ok(report)
}

/// Stage `me/`, `mc/`, and `mr/` writes into an existing atomic `WriteBatch`.
pub fn stage_identity_put(
    engine: &dyn StorageEngine,
    batch: &mut WriteBatch,
    generation: u64,
    koid: &KOID,
    rc: &ReverseContribution,
) -> KResult<OwnerCapacity> {
    let cap_key = encode_capacity_key(generation, &rc.scope, rc.class);
    let cur = match engine.get(&cap_key)? {
        Some(raw) => decode_capacity_value(&raw)?,
        None => OwnerCapacity {
            verified: true,
            ..Default::default()
        },
    };
    let next = checked_capacity_add(cur, rc.charged_bytes)?;
    let id_key = encode_identity_key(P_MEM_EVENT, generation, &rc.scope, &rc.identity);
    let rev_key = encode_reverse_key(generation, koid);
    let rev_val = encode_reverse_value(rc);
    batch.puts.push((id_key, rev_val.clone()));
    batch.puts.push((rev_key, rev_val));
    batch.puts.push((cap_key, encode_capacity_value(&next)));
    Ok(next)
}

/// Stage atomic deletion of `me/`, `mr/`, and capacity decrement for an erased KOID.
pub fn stage_identity_delete(
    engine: &dyn StorageEngine,
    batch: &mut WriteBatch,
    generation: u64,
    koid: &KOID,
) -> KResult<Option<OwnerCapacity>> {
    let rev_key = encode_reverse_key(generation, koid);
    let Some(raw_rev) = engine.get(&rev_key)? else {
        return Ok(None);
    };
    let rc = decode_reverse_value(&raw_rev)?;
    let cap_key = encode_capacity_key(generation, &rc.scope, rc.class);
    let cur = match engine.get(&cap_key)? {
        Some(raw) => decode_capacity_value(&raw)?,
        None => {
            return Err(KError::InvalidObject(
                "missing owner capacity row on delete".into(),
            ))
        }
    };
    let next = checked_capacity_sub(cur, rc.charged_bytes)?;
    let id_key = encode_identity_key(P_MEM_EVENT, generation, &rc.scope, &rc.identity);
    batch.dels.push(id_key);
    batch.dels.push(rev_key);
    batch.puts.push((cap_key, encode_capacity_value(&next)));
    Ok(Some(next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::store::MemoryEngine;

    fn sample_scope() -> PersistedOwnerScope {
        PersistedOwnerScope {
            key_version: 1,
            owner_token: [0x42; 32],
        }
    }

    fn sample_rev(identity: &str, bytes: u64) -> ReverseContribution {
        ReverseContribution {
            class: MemoryRecordClass::Evidence,
            version: 1,
            charged_bytes: bytes,
            digest: [0xAA; 32],
            scope: sample_scope(),
            identity: identity.into(),
        }
    }

    #[test]
    fn reverse_value_roundtrips_and_rejects_corruption() {
        let rc = sample_rev("ev-123", 512);
        let mut enc = encode_reverse_value(&rc);
        assert_eq!(decode_reverse_value(&enc).unwrap(), rc);
        enc.push(0);
        assert!(decode_reverse_value(&enc).is_err());

        let mut bad_ver = encode_reverse_value(&rc);
        bad_ver[0] = 9;
        assert!(decode_reverse_value(&bad_ver).is_err());
    }

    #[test]
    fn checked_capacity_rejects_overflow_and_underflow() {
        let max = OwnerCapacity {
            count: u64::MAX,
            encoded_bytes: 0,
            revision: 0,
            verified: true,
        };
        assert!(checked_capacity_add(max, 1).is_err());

        let max_bytes = OwnerCapacity {
            count: 1,
            encoded_bytes: u64::MAX,
            revision: 0,
            verified: true,
        };
        assert!(checked_capacity_add(max_bytes, 1).is_err());

        let zero = OwnerCapacity::default();
        assert!(checked_capacity_sub(zero, 1).is_err());
    }

    #[test]
    fn parity_checks_reverse_entry_contents_not_just_presence() {
        let koid = KOID(7u128.to_be_bytes());
        let c = IdentityContribution {
            koid,
            version: 2,
            digest: [0x11; 32],
            charged_bytes: 120,
            has_reverse: true,
        };
        let mut canonical = HashMap::new();
        canonical.insert("ev-7".into(), c);
        let indexed = canonical.clone();

        let mut reverse = HashMap::new();
        reverse.insert(
            koid,
            ReverseContribution {
                class: MemoryRecordClass::Evidence,
                version: 2,
                charged_bytes: 999, // mismatched!
                digest: [0x11; 32],
                scope: sample_scope(),
                identity: "ev-7".into(),
            },
        );
        let report = compare_owner_inventory_with_reverse(&canonical, &indexed, &reverse).unwrap();
        assert!(!report.is_clean());
        assert_eq!(report.mismatched_record_bytes, 1);
    }

    #[test]
    fn atomic_stage_put_and_delete_roundtrip_on_memory_engine() {
        let engine = MemoryEngine::new();
        let koid = KOID(42u128.to_be_bytes());
        let rc = sample_rev("ev-42", 256);

        let mut put_batch = WriteBatch::default();
        let after_put = stage_identity_put(&engine, &mut put_batch, 1, &koid, &rc).unwrap();
        assert_eq!(after_put.count, 1);
        assert_eq!(after_put.encoded_bytes, 256);
        engine.write_batch(&put_batch).unwrap();

        let id_key = encode_identity_key(P_MEM_EVENT, 1, &rc.scope, &rc.identity);
        assert!(engine.get(&id_key).unwrap().is_some());

        let mut del_batch = WriteBatch::default();
        let after_del = stage_identity_delete(&engine, &mut del_batch, 1, &koid)
            .unwrap()
            .unwrap();
        assert_eq!(after_del.count, 0);
        assert_eq!(after_del.encoded_bytes, 0);
        engine.write_batch(&del_batch).unwrap();
        assert!(engine.get(&id_key).unwrap().is_none());
    }
}
