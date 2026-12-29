#![allow(dead_code)] // P0-3a phase-a foundation codec; wired into append/erasure hooks in P0-3b.
//! P0-3a (LLD §1) — owner-scoped memory identity, receipt, capacity, and reverse
//! contribution index codec & differential parity foundation.
//!
//! Uses distinct, collision-checked key family prefixes (`me/`, `mb/`, `mc/`, `mr/`),
//! format byte `1`, big-endian fixed integers, opaque `PersistedOwnerScope` tokens
//! (NEVER raw tenant/owner strings in persisted storage keys), length-delimited
//! identity keys, and fixed 16-byte canonical KOIDs. Decoders strictly reject
//! trailing bytes, unknown format versions, and impossible lengths.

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

/// Application-side scope tuple keeping `None` (absent tenant) distinct from
/// `Some("")` (empty tenant). Never serialized directly into persisted keys (116-01).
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

    /// Derive a domain-separated opaque `PersistedOwnerScope` token using a caller-supplied
    /// key material slice (never invent a local fallback key).
    pub fn derive_persisted(&self, key_version: u32, domain_key: &[u8]) -> PersistedOwnerScope {
        let mut h = Sha256::new();
        h.update(b"aikoql:owner-scope:v1");
        h.update(key_version.to_be_bytes());
        h.update((domain_key.len() as u32).to_be_bytes());
        h.update(domain_key);
        match self.tenant.as_deref() {
            None => h.update([0u8]),
            Some(t) => {
                h.update([1u8]);
                h.update((t.len() as u32).to_be_bytes());
                h.update(t.as_bytes());
            }
        }
        h.update((self.owner.len() as u32).to_be_bytes());
        h.update(self.owner.as_bytes());
        let mut owner_token = [0u8; 32];
        owner_token.copy_from_slice(&h.finalize());
        PersistedOwnerScope {
            key_version,
            owner_token,
        }
    }
}

/// Opaque persisted owner scope (116-01): carries only a key version and a
/// domain-separated 32-byte token — never raw tenant or owner names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PersistedOwnerScope {
    pub key_version: u32,
    pub owner_token: [u8; 32],
}

/// Incrementally maintained per-owner, per-class capacity value (`mc/`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnerCapacity {
    pub count: u64,
    pub encoded_bytes: u64,
    pub revision: u64,
    pub verified: bool,
}

/// Individual identity contribution compared during shadow parity verification (116-02).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityContribution {
    pub koid: KOID,
    pub version: u64,
    pub digest: [u8; 32],
    pub charged_bytes: u64,
    pub has_reverse: bool,
}

/// Result of comparing derived `me/`/`mb/`/`mc/`/`mr/` rows against canonical inventory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParityReport {
    pub canonical_count: u64,
    pub indexed_count: u64,
    pub canonical_bytes: u64,
    pub indexed_bytes: u64,
    pub missing_identities: usize,
    pub orphan_identities: usize,
    pub mismatched_digests: usize,
    pub mismatched_record_bytes: usize,
    pub mismatched_versions: usize,
    pub mismatched_koids: usize,
    pub missing_reverse_entries: usize,
}

impl ParityReport {
    pub fn is_clean(&self) -> bool {
        self.canonical_count == self.indexed_count
            && self.canonical_bytes == self.indexed_bytes
            && self.missing_identities == 0
            && self.orphan_identities == 0
            && self.mismatched_digests == 0
            && self.mismatched_record_bytes == 0
            && self.mismatched_versions == 0
            && self.mismatched_koids == 0
            && self.missing_reverse_entries == 0
    }
}

fn push_scope(out: &mut Vec<u8>, scope: &PersistedOwnerScope) {
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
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

fn read_scope(buf: &mut &[u8]) -> KResult<PersistedOwnerScope> {
    let key_version = read_u32(buf)?;
    if buf.len() < 32 {
        return Err(KError::Codec(
            "truncated owner_token in identity key".into(),
        ));
    }
    let mut owner_token = [0u8; 32];
    owner_token.copy_from_slice(&buf[..32]);
    *buf = &buf[32..];
    Ok(PersistedOwnerScope {
        key_version,
        owner_token,
    })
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

fn ensure_eof(buf: &[u8]) -> KResult<()> {
    if !buf.is_empty() {
        return Err(KError::Codec(format!(
            "trailing bytes in identity record ({} bytes)",
            buf.len()
        )));
    }
    Ok(())
}

/// Encode an `me/` (event identity) or `mb/` (batch identity) key using an
/// opaque `PersistedOwnerScope` token (no raw tenant/owner names in keys).
pub fn encode_identity_key(
    prefix: &[u8],
    generation: u64,
    scope: &PersistedOwnerScope,
    identity: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1 + 8 + 36 + 4 + identity.len());
    out.extend_from_slice(prefix);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    push_scope(&mut out, scope);
    push_str(&mut out, identity);
    out
}

/// Strictly decode an `me/` or `mb/` key, rejecting unknown versions and trailing bytes.
pub fn decode_identity_key(
    prefix: &[u8],
    raw: &[u8],
) -> KResult<(u64, PersistedOwnerScope, String)> {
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
    let scope = read_scope(&mut buf)?;
    let identity = read_str(&mut buf)?;
    ensure_eof(buf)?;
    Ok((generation, scope, identity))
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

/// Encode an `mc/` capacity key for an opaque owner scope and record class.
pub fn encode_capacity_key(
    generation: u64,
    scope: &PersistedOwnerScope,
    class: MemoryRecordClass,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_CAPACITY.len() + 1 + 8 + 36 + 1);
    out.extend_from_slice(P_MEM_CAPACITY);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    push_scope(&mut out, scope);
    out.push(class as u8);
    out
}

/// Strictly decode an `mc/` capacity key.
pub fn decode_capacity_key(raw: &[u8]) -> KResult<(u64, PersistedOwnerScope, MemoryRecordClass)> {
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
    let scope = read_scope(&mut buf)?;
    let class = MemoryRecordClass::from_byte(read_u8(&mut buf)?)?;
    ensure_eof(buf)?;
    Ok((generation, scope, class))
}

/// Differential parity comparator checking every individual contribution
/// (identity, KOID, version, digest, charged_bytes, and reverse row presence) —
/// aggregate equality alone never passes (116-02).
pub fn compare_owner_inventory(
    canonical: &HashMap<String, IdentityContribution>,
    indexed: &HashMap<String, IdentityContribution>,
) -> ParityReport {
    let mut report = ParityReport {
        canonical_count: canonical.len() as u64,
        indexed_count: indexed.len() as u64,
        canonical_bytes: canonical.values().map(|c| c.charged_bytes).sum(),
        indexed_bytes: indexed.values().map(|c| c.charged_bytes).sum(),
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
                if !i.has_reverse {
                    report.missing_reverse_entries += 1;
                }
            }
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

    fn contrib(koid: u128, version: u64, digest: u8, bytes: u64) -> IdentityContribution {
        IdentityContribution {
            koid: KOID(koid.to_be_bytes()),
            version,
            digest: [digest; 32],
            charged_bytes: bytes,
            has_reverse: true,
        }
    }

    #[test]
    fn persisted_scope_is_opaque_and_distinguishes_absent_vs_empty_tenant() {
        let key = b"test-domain-key-32-bytes-minimum!";
        let s_none = OwnerScope {
            tenant: None,
            owner: "alice".into(),
        }
        .derive_persisted(1, key);
        let s_empty = OwnerScope {
            tenant: Some(String::new()),
            owner: "alice".into(),
        }
        .derive_persisted(1, key);
        assert_ne!(s_none, s_empty);

        let k_none = encode_identity_key(P_MEM_EVENT, 7, &s_none, "ev-1");
        let k_empty = encode_identity_key(P_MEM_EVENT, 7, &s_empty, "ev-1");
        assert_ne!(k_none, k_empty);
        // 116-01: raw owner name must never appear in persisted key bytes.
        assert!(!k_none.windows(5).any(|w| w == b"alice"));
        assert_eq!(
            decode_identity_key(P_MEM_EVENT, &k_none).unwrap(),
            (7, s_none, "ev-1".into())
        );
    }

    #[test]
    fn decoders_reject_trailing_bytes_and_unknown_versions() {
        let scope = OwnerScope {
            tenant: Some("acme".into()),
            owner: "bob".into(),
        }
        .derive_persisted(2, b"test-domain-key");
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
    fn parity_report_rejects_swapped_per_record_bytes_even_when_totals_match() {
        // 116-02: A(100)+B(200) == 300 and A(200)+B(100) == 300, must NOT pass!
        let mut canonical = HashMap::new();
        canonical.insert("a".into(), contrib(1, 1, 1, 100));
        canonical.insert("b".into(), contrib(2, 1, 2, 200));

        let mut indexed = canonical.clone();
        assert!(compare_owner_inventory(&canonical, &indexed).is_clean());

        indexed.get_mut("a").unwrap().charged_bytes = 200;
        indexed.get_mut("b").unwrap().charged_bytes = 100;
        let report = compare_owner_inventory(&canonical, &indexed);
        assert!(!report.is_clean());
        assert_eq!(report.canonical_bytes, report.indexed_bytes);
        assert_eq!(report.mismatched_record_bytes, 2);

        // Also catch version, KOID, and missing reverse row.
        let mut bad = canonical.clone();
        bad.get_mut("a").unwrap().version = 9;
        bad.get_mut("a").unwrap().koid = KOID(99u128.to_be_bytes());
        bad.get_mut("b").unwrap().has_reverse = false;
        let r2 = compare_owner_inventory(&canonical, &bad);
        assert!(!r2.is_clean());
        assert_eq!(r2.mismatched_versions, 1);
        assert_eq!(r2.mismatched_koids, 1);
        assert_eq!(r2.missing_reverse_entries, 1);
    }
}
