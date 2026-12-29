#![allow(dead_code)] // P0-3a phase-a foundation codec; wired into append/erasure hooks in P0-3b.
//! P0-3a (LLD §1) — owner-scoped memory identity, receipt, capacity, and reverse
//! contribution index codec & differential parity foundation.
//!
//! Uses distinct, collision-checked key family prefixes (`me/`, `mb/`, `mc/`, `mr/`),
//! format byte `1`, big-endian fixed integers, explicit option tags (keeping absent
//! tenant distinct from empty tenant), length-delimited variable fields, and fixed
//! 16-byte canonical KOIDs. Decoders strictly reject trailing bytes, unknown format
//! versions, and impossible lengths.

use super::*;

pub const IDENTITY_FORMAT_V1: u8 = 1;
pub const P_MEM_EVENT: &[u8] = b"me/";
pub const P_MEM_BATCH: &[u8] = b"mb/";
pub const P_MEM_CAPACITY: &[u8] = b"mc/";
pub const P_MEM_REVERSE: &[u8] = b"mr/";

/// Common projection lifecycle phase (LLD §0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexPhase {
    Off,
    Build,
    Shadow,
    Canary,
    Active,
    Dirty,
}

/// Record class tracked by owner-scoped capacity counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MemoryRecordClass {
    Evidence = 1,
    Receipt = 2,
}

impl MemoryRecordClass {
    fn from_byte(b: u8) -> KResult<Self> {
        match b {
            1 => Ok(Self::Evidence),
            2 => Ok(Self::Receipt),
            other => Err(KError::Codec(format!(
                "unknown memory record class {other}"
            ))),
        }
    }
}

/// Scope tuple keeping `None` (absent tenant) distinct from `Some("")` (empty tenant).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OwnerScope {
    pub tenant: Option<String>,
    pub owner: String,
}

impl OwnerScope {
    pub fn from_subject(subject: &Subject) -> Self {
        Self {
            tenant: subject.tenant.clone(),
            owner: subject.name.clone(),
        }
    }
}

/// Incrementally maintained per-owner, per-class capacity value (`mc/`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnerCapacity {
    pub count: u64,
    pub encoded_bytes: u64,
    pub revision: u64,
    pub verified: bool,
}

/// Result of comparing derived `me/`/`mb/`/`mc/` rows against canonical inventory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParityReport {
    pub canonical_count: u64,
    pub indexed_count: u64,
    pub canonical_bytes: u64,
    pub indexed_bytes: u64,
    pub missing_identities: usize,
    pub orphan_identities: usize,
    pub mismatched_digests: usize,
}

impl ParityReport {
    pub fn is_clean(&self) -> bool {
        self.canonical_count == self.indexed_count
            && self.canonical_bytes == self.indexed_bytes
            && self.missing_identities == 0
            && self.orphan_identities == 0
            && self.mismatched_digests == 0
    }
}

fn push_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => out.push(0),
        Some(v) => {
            out.push(1);
            out.extend_from_slice(&(v.len() as u32).to_be_bytes());
            out.extend_from_slice(v.as_bytes());
        }
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn read_u8(buf: &mut &[u8]) -> KResult<u8> {
    if buf.is_empty() {
        return Err(KError::Codec("truncated identity key/value (u8)".into()));
    }
    let b = buf[0];
    *buf = &buf[1..];
    Ok(b)
}

fn read_u32(buf: &mut &[u8]) -> KResult<u32> {
    if buf.len() < 4 {
        return Err(KError::Codec("truncated identity key/value (u32)".into()));
    }
    let v = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    *buf = &buf[4..];
    Ok(v)
}

fn read_u64(buf: &mut &[u8]) -> KResult<u64> {
    if buf.len() < 8 {
        return Err(KError::Codec("truncated identity key/value (u64)".into()));
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[..8]);
    *buf = &buf[8..];
    Ok(u64::from_be_bytes(b))
}

fn read_str(buf: &mut &[u8]) -> KResult<String> {
    let len = read_u32(buf)? as usize;
    if buf.len() < len {
        return Err(KError::Codec(
            "truncated or impossible string length".into(),
        ));
    }
    let s = std::str::from_utf8(&buf[..len])
        .map_err(|e| KError::Codec(format!("invalid utf8 in identity key: {e}")))?
        .to_string();
    *buf = &buf[len..];
    Ok(s)
}

fn read_opt_str(buf: &mut &[u8]) -> KResult<Option<String>> {
    match read_u8(buf)? {
        0 => Ok(None),
        1 => Ok(Some(read_str(buf)?)),
        tag => Err(KError::Codec(format!("invalid option tag {tag}"))),
    }
}

fn ensure_eof(buf: &[u8]) -> KResult<()> {
    if !buf.is_empty() {
        return Err(KError::Codec(format!(
            "trailing bytes in identity record ({} bytes)",
            buf.len()
        )));
    }
    Ok(())
}

/// Encode an `me/` (event identity) or `mb/` (batch identity) key.
pub fn encode_identity_key(
    prefix: &[u8],
    generation: u64,
    scope: &OwnerScope,
    identity: &str,
) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(prefix.len() + 1 + 8 + 16 + scope.owner.len() + identity.len());
    out.extend_from_slice(prefix);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    push_opt_str(&mut out, scope.tenant.as_deref());
    push_str(&mut out, &scope.owner);
    push_str(&mut out, identity);
    out
}

/// Strictly decode an `me/` or `mb/` key, rejecting unknown versions and trailing bytes.
pub fn decode_identity_key(prefix: &[u8], raw: &[u8]) -> KResult<(u64, OwnerScope, String)> {
    let mut buf = raw
        .strip_prefix(prefix)
        .ok_or_else(|| KError::Codec("identity key prefix mismatch".into()))?;
    let ver = read_u8(&mut buf)?;
    if ver != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported identity key format version {ver}"
        )));
    }
    let generation = read_u64(&mut buf)?;
    let tenant = read_opt_str(&mut buf)?;
    let owner = read_str(&mut buf)?;
    let identity = read_str(&mut buf)?;
    ensure_eof(buf)?;
    Ok((generation, OwnerScope { tenant, owner }, identity))
}

/// Encode an `mc/` owner capacity value.
pub fn encode_capacity_value(cap: &OwnerCapacity) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 24 + 1);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&cap.count.to_be_bytes());
    out.extend_from_slice(&cap.encoded_bytes.to_be_bytes());
    out.extend_from_slice(&cap.revision.to_be_bytes());
    out.push(u8::from(cap.verified));
    out
}

/// Strictly decode an `mc/` owner capacity value.
pub fn decode_capacity_value(raw: &[u8]) -> KResult<OwnerCapacity> {
    let mut buf = raw;
    let ver = read_u8(&mut buf)?;
    if ver != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported capacity value format version {ver}"
        )));
    }
    let count = read_u64(&mut buf)?;
    let encoded_bytes = read_u64(&mut buf)?;
    let revision = read_u64(&mut buf)?;
    let verified = match read_u8(&mut buf)? {
        0 => false,
        1 => true,
        b => return Err(KError::Codec(format!("invalid verified flag {b}"))),
    };
    ensure_eof(buf)?;
    Ok(OwnerCapacity {
        count,
        encoded_bytes,
        revision,
        verified,
    })
}

/// Encode an `mr/` reverse contribution key: `mr/ | fmt | gen BE64 | KOID(16)`.
pub fn encode_reverse_key(generation: u64, koid: &KOID) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_REVERSE.len() + 1 + 8 + 16);
    out.extend_from_slice(P_MEM_REVERSE);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(koid.as_bytes());
    out
}

/// Encode an `mc/` capacity key for an owner and record class.
pub fn encode_capacity_key(
    generation: u64,
    scope: &OwnerScope,
    class: MemoryRecordClass,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_CAPACITY.len() + 1 + 8 + 16 + scope.owner.len() + 1);
    out.extend_from_slice(P_MEM_CAPACITY);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    push_opt_str(&mut out, scope.tenant.as_deref());
    push_str(&mut out, &scope.owner);
    out.push(class as u8);
    out
}

/// Strictly decode an `mc/` capacity key.
pub fn decode_capacity_key(raw: &[u8]) -> KResult<(u64, OwnerScope, MemoryRecordClass)> {
    let mut buf = raw
        .strip_prefix(P_MEM_CAPACITY)
        .ok_or_else(|| KError::Codec("capacity key prefix mismatch".into()))?;
    let ver = read_u8(&mut buf)?;
    if ver != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported capacity key format version {ver}"
        )));
    }
    let generation = read_u64(&mut buf)?;
    let tenant = read_opt_str(&mut buf)?;
    let owner = read_str(&mut buf)?;
    let class = MemoryRecordClass::from_byte(read_u8(&mut buf)?)?;
    ensure_eof(buf)?;
    Ok((generation, OwnerScope { tenant, owner }, class))
}

/// Differential parity comparator between canonical identity->(digest, bytes)
/// and indexed identity->(digest, bytes) maps.
pub fn compare_owner_inventory(
    canonical: &HashMap<String, ([u8; 32], u64)>,
    indexed: &HashMap<String, ([u8; 32], u64)>,
) -> ParityReport {
    let mut report = ParityReport {
        canonical_count: canonical.len() as u64,
        indexed_count: indexed.len() as u64,
        canonical_bytes: canonical.values().map(|(_, b)| *b).sum(),
        indexed_bytes: indexed.values().map(|(_, b)| *b).sum(),
        ..Default::default()
    };
    for (id, (dig, _)) in canonical {
        match indexed.get(id) {
            None => report.missing_identities += 1,
            Some((idig, _)) if idig != dig => report.mismatched_digests += 1,
            Some(_) => {}
        }
    }
    for id in indexed.keys() {
        if !canonical.contains_key(id) {
            report.orphan_identities += 1;
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_and_empty_tenant_encode_distinctly() {
        let s_none = OwnerScope {
            tenant: None,
            owner: "alice".into(),
        };
        let s_empty = OwnerScope {
            tenant: Some(String::new()),
            owner: "alice".into(),
        };
        let k_none = encode_identity_key(P_MEM_EVENT, 7, &s_none, "ev-1");
        let k_empty = encode_identity_key(P_MEM_EVENT, 7, &s_empty, "ev-1");
        assert_ne!(k_none, k_empty);
        assert_eq!(
            decode_identity_key(P_MEM_EVENT, &k_none).unwrap(),
            (7, s_none, "ev-1".into())
        );
        assert_eq!(
            decode_identity_key(P_MEM_EVENT, &k_empty).unwrap(),
            (7, s_empty, "ev-1".into())
        );
    }

    #[test]
    fn decoders_reject_trailing_bytes_and_unknown_versions() {
        let scope = OwnerScope {
            tenant: Some("acme".into()),
            owner: "bob".into(),
        };
        let mut key = encode_identity_key(P_MEM_BATCH, 3, &scope, "batch-9");
        key.push(0xFF);
        assert!(decode_identity_key(P_MEM_BATCH, &key).is_err());

        let mut bad_ver = encode_identity_key(P_MEM_BATCH, 3, &scope, "batch-9");
        bad_ver[P_MEM_BATCH.len()] = 99;
        assert!(decode_identity_key(P_MEM_BATCH, &bad_ver).is_err());

        let cap = OwnerCapacity {
            count: 42,
            encoded_bytes: 8_192,
            revision: 5,
            verified: true,
        };
        let mut cval = encode_capacity_value(&cap);
        assert_eq!(decode_capacity_value(&cval).unwrap(), cap);
        cval.push(0);
        assert!(decode_capacity_value(&cval).is_err());
    }

    #[test]
    fn parity_report_detects_missing_orphan_and_digest_mismatch() {
        let mut canonical = HashMap::new();
        canonical.insert("a".into(), ([1u8; 32], 100));
        canonical.insert("b".into(), ([2u8; 32], 200));

        let mut indexed = canonical.clone();
        assert!(compare_owner_inventory(&canonical, &indexed).is_clean());

        indexed.remove("b");
        indexed.insert("c".into(), ([3u8; 32], 200));
        indexed.insert("a".into(), ([9u8; 32], 100));
        let report = compare_owner_inventory(&canonical, &indexed);
        assert!(!report.is_clean());
        assert_eq!(report.missing_identities, 1);
        assert_eq!(report.orphan_identities, 1);
        assert_eq!(report.mismatched_digests, 1);
    }
}
