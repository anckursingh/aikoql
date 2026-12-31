//! Knowledge Repository — the kernel's storage boundary.
//!
//! Owns the persisted key schema and all low-level encode/decode details so the
//! transaction orchestrator in `transaction::kernel` does not know how keys are
//! laid out.
//!
//! ## Key layout (R6 remediation)
//!
//! All persistent state lives in a flat keyspace with namespace prefixes.
//! BTree `range()` scans are naturally prefix-scoped (log N + matches).
//!
//! | Prefix    | Key format                          | Purpose                  |
//! |-----------|-------------------------------------|--------------------------|
//! | `ko/`     | `ko/<koid(16)>/<ts(8)>`            | Object versions (MVCC)   |
//! | `head/`   | `head/<koid(16)>`                   | Current head pointer     |
//! | `ke/`     | `ke/<seq(8)>`                       | Knowledge event journal  |
//! | `tomb/`   | `tomb/<koid(16)>`                   | Tombstone markers        |
//! | `idem/`   | `idem/<key>`                        | Idempotency dedup        |
//! | `sub/`    | `sub/<sub_id>`                      | Event subscriptions      |
//! | `relo/`   | `relo/<src(16)>/<rel>/<dst(16)>`   | Outbound relationship idx|
//! | `reli/`   | `reli/<dst(16)>/<rel>/<src(16)>`   | Inbound relationship idx |
//! | `type/`   | `type/<type_name>/<koid(16)>`      | Type-scoped secondary idx|
//! | `meta/`   | `meta/journal`                      | Journal head counter     |
//! | `meta/`   | `meta/type_index`                   | Type-index backfill marker|
//!
//! R9: `scan_by_type` walks `type/<type_name>/` instead of the whole `head/`
//! space (log N + per-type instead of N). The index is a candidate set —
//! readers still verify the payload's `type_name` so stale entries from type
//! changes are harmless.

use crate::knowledge::codec::{self, Dec, Enc, ScoringRecord};
use crate::knowledge::kom::*;
use crate::knowledge::notify::{EventFilter, SubscriptionRecord};
use crate::storage::cache::KnowledgeCache;
use crate::storage::store::{StorageEngine, WriteBatch};
use rand::RngCore;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

const P_OBJ: &[u8] = b"ko/";
const P_HEAD: &[u8] = b"head/";
const P_AUTH_HEAD: &[u8] = b"auth/head/";
const P_KE: &[u8] = b"ke/";
/// AK-7: the content hash of an erased document whose uploaded bytes the server still has to remove.
const P_ERASED_DOC: &[u8] = b"edoc/";
/// AK-7: the text of a hashed event note, by event seq (an erase deletes it).
const P_KN: &[u8] = b"kn/";
const P_TOMB: &[u8] = b"tomb/";
const P_IDEM: &[u8] = b"idem/";
const P_SUB: &[u8] = b"sub/";
const P_REL_OUT: &[u8] = b"relo/";
const P_REL_IN: &[u8] = b"reli/";
/// Valid governed decisions by target and the review-state ordering key.
const P_REVIEW_DECISION: &[u8] = b"gdec/";
const P_TYPE: &[u8] = b"type/";
const P_MCP_LOOKUP: &[u8] = b"mcp-lookup/";
const K_MCP_LOOKUP: &[u8] = b"meta/mcp_lookup_journal";
const K_JOURNAL: &[u8] = b"meta/journal";
const K_TYPE_INDEX: &[u8] = b"meta/type_index";
const K_REVIEW_DECISION_INDEX: &[u8] = b"meta/review_decision_index";
/// The tenant-scoped type index: `ttype/` + tenant tag + type name + koid. A reader walks only
/// its own tenant's entries, so what it examines never depends on another tenant's data.
const P_TTYPE: &[u8] = b"ttype/";
/// Recorded source-table heads, keyed by tenant and source before the KOID.
const P_SOURCE_TABLE: &[u8] = b"stable/";
const K_SOURCE_TABLE_INDEX: &[u8] = b"meta/source_table_trusted_index";
const K_SOURCE_TABLE_SECRET: &[u8] = b"meta/source_table_index_secret";
const P_SOURCE_AUTH: &[u8] = b"ssauth/";
const P_SOURCE_REG_AUTH: &[u8] = b"srgauth/";
const P_ACTIVE_SOURCE_REG: &[u8] = b"sractive/";
const P_SOURCE_REG_NAME: &[u8] = b"srname/";
/// Written last by the tenant-index backfill; a read without it refuses (never answers empty).
const K_TENANT_TYPE_INDEX: &[u8] = b"meta/tenant_type_index";
/// Heads read and written per backfill batch: one page at a time, never the whole store.
const BACKFILL_PAGE: usize = 256;
/// AK-7: the journal seq of the newest legal erase. Replicated with the erase, so a standby knows to purge too.
const K_ERASE_SEQ: &[u8] = b"meta/erase_seq";

pub(crate) fn obj_key(k: &KOID, commit_ts: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(3 + KOID_LEN + 8);
    v.extend_from_slice(P_OBJ);
    v.extend_from_slice(k.as_bytes());
    v.extend_from_slice(&commit_ts.to_be_bytes());
    v
}

pub(crate) fn obj_prefix(k: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(3 + KOID_LEN);
    v.extend_from_slice(P_OBJ);
    v.extend_from_slice(k.as_bytes());
    v
}
fn head_key(k: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN);
    v.extend_from_slice(P_HEAD);
    v.extend_from_slice(k.as_bytes());
    v
}
fn kn_key(seq: u64) -> Vec<u8> {
    [P_KN, &seq.to_be_bytes()[..]].concat()
}
fn ke_key(seq: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(3 + 8);
    v.extend_from_slice(P_KE);
    v.extend_from_slice(&seq.to_be_bytes());
    v
}
fn tomb_key(k: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN);
    v.extend_from_slice(P_TOMB);
    v.extend_from_slice(k.as_bytes());
    v
}
fn idem_key(k: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + k.len());
    v.extend_from_slice(P_IDEM);
    v.extend_from_slice(k.as_bytes());
    v
}
fn sub_key(id: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + id.len());
    v.extend_from_slice(P_SUB);
    v.extend_from_slice(id.as_bytes());
    v
}

// ---- relationship index keys ----
fn rel_out_key(src: &KOID, rel_type: &str, dst: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN + 1 + rel_type.len() + 1 + KOID_LEN);
    v.extend_from_slice(P_REL_OUT);
    v.extend_from_slice(src.as_bytes());
    v.push(b'/');
    v.extend_from_slice(rel_type.as_bytes());
    v.push(b'/');
    v.extend_from_slice(dst.as_bytes());
    v
}
fn rel_out_prefix_src(src: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN + 1);
    v.extend_from_slice(P_REL_OUT);
    v.extend_from_slice(src.as_bytes());
    v.push(b'/');
    v
}
fn rel_out_prefix_src_type(src: &KOID, rel_type: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN + 1 + rel_type.len() + 1);
    v.extend_from_slice(P_REL_OUT);
    v.extend_from_slice(src.as_bytes());
    v.push(b'/');
    v.extend_from_slice(rel_type.as_bytes());
    v.push(b'/');
    v
}
fn rel_in_key(dst: &KOID, rel_type: &str, src: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN + 1 + rel_type.len() + 1 + KOID_LEN);
    v.extend_from_slice(P_REL_IN);
    v.extend_from_slice(dst.as_bytes());
    v.push(b'/');
    v.extend_from_slice(rel_type.as_bytes());
    v.push(b'/');
    v.extend_from_slice(src.as_bytes());
    v
}
fn rel_in_prefix_dst(dst: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN + 1);
    v.extend_from_slice(P_REL_IN);
    v.extend_from_slice(dst.as_bytes());
    v.push(b'/');
    v
}
fn rel_in_prefix_dst_type(dst: &KOID, rel_type: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + KOID_LEN + 1 + rel_type.len() + 1);
    v.extend_from_slice(P_REL_IN);
    v.extend_from_slice(dst.as_bytes());
    v.push(b'/');
    v.extend_from_slice(rel_type.as_bytes());
    v.push(b'/');
    v
}
fn type_key(type_name: &str, koid: &KOID) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + type_name.len() + 1 + KOID_LEN);
    v.extend_from_slice(P_TYPE);
    v.extend_from_slice(type_name.as_bytes());
    v.push(b'/');
    v.extend_from_slice(koid.as_bytes());
    v
}
/// A tenant's fixed-width tag: byte 0 for untenanted, else 1 and 16 bytes of the SHA-256 of the
/// name. Tenant names are already plaintext keys (`__tenants/usage/<name>`), so a keyed hash would
/// hide nothing; readers re-check the tenant, so a collision costs a read, never a leak.
fn tenant_tag(tenant: Option<&str>) -> [u8; 17] {
    use sha2::{Digest, Sha256};
    let mut tag = [0u8; 17];
    if let Some(t) = tenant {
        tag[0] = 1;
        let d = Sha256::new()
            .chain_update(b"aikoql:ttype\0")
            .chain_update(t.as_bytes())
            .finalize();
        tag[1..].copy_from_slice(&d[..16]);
    }
    tag
}
/// `ttype/` + tag + u32 length + type name: exact, so no other type's entries fall under it.
fn ttype_prefix(tenant: Option<&str>, type_name: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(P_TTYPE.len() + 17 + 4 + type_name.len() + KOID_LEN);
    v.extend_from_slice(P_TTYPE);
    v.extend_from_slice(&tenant_tag(tenant));
    v.extend_from_slice(&(type_name.len() as u32).to_be_bytes());
    v.extend_from_slice(type_name.as_bytes());
    v
}
fn ttype_key(tenant: Option<&str>, type_name: &str, koid: &KOID) -> Vec<u8> {
    let mut v = ttype_prefix(tenant, type_name);
    v.extend_from_slice(koid.as_bytes());
    v
}
fn source_table_prefix(secret: &[u8; 32], tenant: Option<&str>, source: &str) -> Vec<u8> {
    let tag = tenant_tag(tenant);
    let mut message = Vec::with_capacity(tag.len() + 4 + source.len());
    message.extend_from_slice(&tag);
    message.extend_from_slice(&(source.len() as u32).to_be_bytes());
    message.extend_from_slice(source.as_bytes());
    let digest = hmac_sha256(secret, &message);
    let mut v = Vec::with_capacity(P_SOURCE_TABLE.len() + digest.len() + KOID_LEN);
    v.extend_from_slice(P_SOURCE_TABLE);
    v.extend_from_slice(&digest);
    v
}
fn source_registration_name_key(secret: &[u8; 32], tenant: Option<&str>, name: &str) -> Vec<u8> {
    let tag = tenant_tag(tenant);
    let mut message = Vec::with_capacity(19 + tag.len() + 4 + name.len());
    message.extend_from_slice(b"source-registration\0");
    message.extend_from_slice(&tag);
    message.extend_from_slice(&(name.len() as u32).to_be_bytes());
    message.extend_from_slice(name.as_bytes());
    [P_SOURCE_REG_NAME, hmac_sha256(secret, &message).as_slice()].concat()
}
fn source_table_key(secret: &[u8; 32], tenant: Option<&str>, source: &str, koid: &KOID) -> Vec<u8> {
    let mut v = source_table_prefix(secret, tenant, source);
    v.extend_from_slice(koid.as_bytes());
    v
}
fn memory_name_prefix(
    secret: &[u8; 32],
    tenant: Option<&str>,
    name: &str,
    owner: Option<&str>,
) -> Vec<u8> {
    let kind = if owner.is_some() { b"o" } else { b"n" };
    let owner = owner.unwrap_or_default();
    let message = [
        b"mcp-memory-name\0".as_slice(),
        kind,
        &tenant_tag(tenant),
        &(owner.len() as u64).to_be_bytes(),
        owner.as_bytes(),
        name.as_bytes(),
    ]
    .concat();
    [P_MCP_LOOKUP, kind, &hmac_sha256(secret, &message)].concat()
}

fn conflict_claim_prefix(claim: &KOID) -> Vec<u8> {
    [P_MCP_LOOKUP, b"c", claim.as_bytes()].concat()
}

fn page_koids(prefix: &[u8], rows: Vec<(Vec<u8>, Vec<u8>)>) -> TypePage {
    let mut page = TypePage {
        koids: Vec::with_capacity(rows.len()),
        examined: rows.len(),
        last: rows.last().map(|(k, _)| k.clone()),
    };
    for (k, _v) in rows {
        // an entry of a type whose name extends this one ("T/x") is examined, not returned
        if k.len() != prefix.len() + KOID_LEN {
            continue;
        }
        let mut kb = [0u8; KOID_LEN];
        kb.copy_from_slice(&k[prefix.len()..]);
        page.koids.push(KOID(kb));
    }
    page
}

/// One page of a type index (`Repository::scan_type_page`).
#[derive(Debug, Default)]
pub struct TypePage {
    /// The page's objects of the type, in index order.
    pub koids: Vec<KOID>,
    /// Index entries the page read, entries of other types under the prefix included.
    pub examined: usize,
    /// The cursor for the next page; none when the page is empty and the index ends.
    pub last: Option<Vec<u8>>,
}

fn type_prefix(type_name: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + type_name.len() + 1);
    v.extend_from_slice(P_TYPE);
    v.extend_from_slice(type_name.as_bytes());
    v.push(b'/');
    v
}
fn decode_rel_out_key(key: &[u8]) -> KResult<(KOID, String, KOID)> {
    if key.len() < 5 + KOID_LEN + 1 + 1 + KOID_LEN {
        return Err(KError::Codec("rel out key too short".into()));
    }
    // justified: length guarded above — slice is exactly KOID_LEN bytes, try_into cannot fail
    let src = KOID::from_bytes(key[5..5 + KOID_LEN].try_into().unwrap());
    let tail = &key[5 + KOID_LEN + 1..];
    let split = tail.len() - KOID_LEN - 1;
    let rel_type = String::from_utf8(tail[..split].to_vec())
        .map_err(|_| KError::Codec("rel out key bad utf-8".into()))?;
    // justified: length guarded above — slice is exactly KOID_LEN bytes, try_into cannot fail
    let dst = KOID::from_bytes(tail[split + 1..].try_into().unwrap());
    Ok((src, rel_type, dst))
}
fn decode_rel_in_key(key: &[u8]) -> KResult<(KOID, String, KOID)> {
    if key.len() < 5 + KOID_LEN + 1 + 1 + KOID_LEN {
        return Err(KError::Codec("rel in key too short".into()));
    }
    // justified: length guarded above — slice is exactly KOID_LEN bytes, try_into cannot fail
    let dst = KOID::from_bytes(key[5..5 + KOID_LEN].try_into().unwrap());
    let tail = &key[5 + KOID_LEN + 1..];
    let split = tail.len() - KOID_LEN - 1;
    let rel_type = String::from_utf8(tail[..split].to_vec())
        .map_err(|_| KError::Codec("rel in key bad utf-8".into()))?;
    // justified: length guarded above — slice is exactly KOID_LEN bytes, try_into cannot fail
    let src = KOID::from_bytes(tail[split + 1..].try_into().unwrap());
    Ok((dst, rel_type, src))
}

fn encode_head(version: u64, commit_ts: u64, state: LifecycleState) -> Vec<u8> {
    let mut e = Enc::new();
    e.u64(version);
    e.u64(commit_ts);
    e.u8(state.tag());
    e.buf
}
fn encode_auth_pin(ko: &KnowledgeObject) -> Vec<u8> {
    [ko.version.to_be_bytes(), ko.commit_ts.to_be_bytes()].concat()
}

fn auth_inventory_digest(pins: impl IntoIterator<Item = (KOID, u64, u64)>) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    let mut digest = Sha256::new();
    for (id, version, ts) in pins {
        digest.update(id.as_bytes());
        digest.update(version.to_be_bytes());
        digest.update(ts.to_be_bytes());
    }
    digest.finalize().into()
}

fn decode_head(b: &[u8]) -> KResult<(u64, u64, LifecycleState)> {
    let mut d = Dec::new(b);
    let v = d.u64()?;
    let ts = d.u64()?;
    let st = d.u8()?;
    let st = LifecycleState::from_tag(st).ok_or_else(|| KError::Codec("bad head state".into()))?;
    d.finish()?;
    Ok((v, ts, st))
}
fn encode_journal(seq: u64, audit: [u8; 32], last_ts: u64) -> Vec<u8> {
    let mut e = Enc::new();
    e.u64(seq);
    e.hash256(&audit);
    e.u64(last_ts);
    e.buf
}
fn decode_journal(b: &[u8]) -> KResult<(u64, [u8; 32], u64)> {
    let mut d = Dec::new(b);
    let s = d.u64()?;
    let a = d.hash256()?;
    let t = d.u64()?;
    d.finish()?;
    Ok((s, a, t))
}
fn encode_idem(
    koid: &KOID,
    version: u64,
    commit_ts: u64,
    kind: u8,
    request: Option<&[u8; 32]>,
    tail: Option<u64>,
) -> Vec<u8> {
    let mut e = Enc::new();
    e.raw(koid.as_bytes());
    e.u64(version);
    e.u64(commit_ts);
    // T-70 (POC-4): trailing op-kind tag — the row discriminates which op
    // wrote it, so a key reused across op kinds fails loudly instead of
    // replaying a foreign cell. Appended, not inlined, so rows written
    // before the tag decode leniently as kind None (legacy).
    e.u8(kind);
    // the fingerprint of the request that wrote it, appended the same way: a retry is answered
    // only for the same request
    if let Some(h) = request {
        e.hash256(h);
    }
    // an op-specific tail (split: the subject's version at split time), appended the same way
    if let Some(t) = tail {
        e.u64(t);
    }
    e.buf
}

/// Idempotency row op kinds (T-70).
pub const IDEM_KIND_REMEMBER: u8 = 0;
pub const IDEM_KIND_SUPERSEDE: u8 = 1;

/// Human name of an idempotency row's kind, for conflict messages.
pub fn idem_kind_name(kind: Option<u8>) -> &'static str {
    match kind {
        Some(IDEM_KIND_REMEMBER) => "remember",
        Some(IDEM_KIND_SUPERSEDE) => "supersede",
        Some(_) => "an unknown op",
        None => "a legacy op",
    }
}
fn encode_tomb(payload_hash: [u8; 32], seq: u64) -> Vec<u8> {
    let mut e = Enc::new();
    e.hash256(&payload_hash);
    e.u64(seq);
    e.buf
}
fn decode_tomb(b: &[u8]) -> KResult<([u8; 32], u64)> {
    let mut d = Dec::new(b);
    let h = d.hash256()?;
    let s = d.u64()?;
    d.finish()?;
    Ok((h, s))
}

fn encode_filter(f: &EventFilter) -> Vec<u8> {
    let mut e = Enc::new();
    match &f.koid {
        None => e.u8(0),
        Some(k) => {
            e.u8(1);
            e.raw(k.as_bytes());
        }
    }
    match &f.kinds {
        None => e.u8(0),
        Some(ks) => {
            e.u8(1);
            e.u64(ks.len() as u64);
            for k in ks {
                e.u8(k.tag());
            }
        }
    }
    e.buf
}

fn decode_filter(d: &mut Dec) -> KResult<EventFilter> {
    let koid = match d.u8()? {
        0 => None,
        1 => Some(d.koid()?),
        t => return Err(KError::Codec(format!("invalid filter koid tag {}", t))),
    };
    let kinds = match d.u8()? {
        0 => None,
        1 => {
            let n = d.u64()? as usize;
            let mut ks = Vec::with_capacity(n.min(64));
            for _ in 0..n {
                let tag = d.u8()?;
                ks.push(
                    EventKind::from_tag(tag)
                        .ok_or_else(|| KError::Codec(format!("invalid event kind tag {}", tag)))?,
                );
            }
            Some(ks)
        }
        t => return Err(KError::Codec(format!("invalid filter kinds tag {}", t))),
    };
    Ok(EventFilter { koid, kinds })
}

fn encode_sub(rec: &SubscriptionRecord) -> Vec<u8> {
    let mut e = Enc::new();
    e.raw(&encode_filter(&rec.filter));
    e.u64(rec.last_seq);
    e.buf
}

fn decode_sub(buf: &[u8]) -> KResult<SubscriptionRecord> {
    let mut d = Dec::new(buf);
    let filter = decode_filter(&mut d)?;
    let last_seq = d.u64()?;
    d.finish()?;
    Ok(SubscriptionRecord { filter, last_seq })
}

/// KSE-10 report of a derived-index rebuild: the exact image of the
/// canonical heads, plus what the sweep removed.
pub struct DerivedIndexRebuild {
    pub heads_scanned: usize,
    pub relo_rows: usize,
    pub reli_rows: usize,
    pub type_rows: usize,
    /// Rows removed that decoded fine but referenced nothing canonical.
    pub removed_stale: usize,
    /// Rows removed that failed key decode (corrupt index entries).
    pub removed_invalid: usize,
}

/// The kernel's storage boundary. Hides key layout and low-level encoding.
pub struct KnowledgeRepository {
    engine: Arc<dyn StorageEngine>,
    cache: Option<KnowledgeCache>,
    auth_heads_ready: bool,
}

impl KnowledgeRepository {
    pub fn new(engine: Arc<dyn StorageEngine>) -> Self {
        Self {
            engine,
            cache: None,
            auth_heads_ready: false,
        }
    }

    /// Enable an in-memory LRU cache of heads and object versions.
    pub fn with_cache(&mut self, capacity: usize) {
        self.cache = Some(KnowledgeCache::with_capacity(capacity));
    }

    pub(crate) fn engine(&self) -> &dyn StorageEngine {
        self.engine.as_ref()
    }

    pub(crate) fn constraint_capabilities(&self) -> crate::storage::store::ConstraintCapabilities {
        self.engine.constraint_capabilities()
    }

    pub fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        self.engine().write_batch(batch)
    }

    /// Mint the database-local key for opaque source index prefixes. A primary upgrading from
    /// the first index layout removes its keys in bounded pages. Historical actor names are
    /// caller supplied, so old rows enter the trusted catalog only after connector discovery.
    pub fn ensure_source_table_secret(&self, standby: bool) -> KResult<()> {
        if self.engine().get(K_SOURCE_TABLE_INDEX)?.is_some() {
            self.source_table_secret()?;
            return Ok(());
        }
        if standby {
            return Ok(());
        }
        let mut cursor: Option<Vec<u8>> = None;
        loop {
            let rows = self
                .engine()
                .scan_page(P_SOURCE_TABLE, cursor.as_deref(), BACKFILL_PAGE)?;
            let Some((last, _)) = rows.last() else {
                break;
            };
            cursor = Some(last.clone());
            let mut batch = WriteBatch::new();
            for (key, _) in rows {
                batch.del(key);
            }
            self.write_batch(&batch)?;
        }
        let secret = match self.engine().get(K_SOURCE_TABLE_SECRET)? {
            Some(raw) => raw
                .try_into()
                .map_err(|_| KError::Codec("invalid source-table index secret".into()))?,
            None => {
                let mut secret = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut secret);
                secret
            }
        };
        let mut batch = WriteBatch::new();
        batch.del(K_MCP_LOOKUP.to_vec());
        batch.del(b"meta/source_table_index".to_vec());
        batch.put(K_SOURCE_TABLE_SECRET.to_vec(), secret.to_vec());
        batch.put(K_SOURCE_TABLE_INDEX.to_vec(), vec![]);
        self.write_batch(&batch)
    }

    /// Dedicated native memory writer provenance, committed alongside the object.
    pub(crate) fn memory_evidence_written(&self, id: &KOID) -> KResult<bool> {
        Ok(self
            .engine()
            .get(&[b"memory-evidence-writer-v1/".as_slice(), id.as_bytes()].concat())?
            .as_deref()
            == Some(&[1]))
    }

    pub(crate) fn record_memory_evidence_writer(&self, batch: &mut WriteBatch, id: &KOID) {
        batch.put(
            [b"memory-evidence-writer-v1/".as_slice(), id.as_bytes()].concat(),
            vec![1],
        );
    }

    pub(crate) fn delete_memory_evidence_writer(&self, batch: &mut WriteBatch, id: &KOID) {
        batch.del([b"memory-evidence-writer-v1/".as_slice(), id.as_bytes()].concat());
        batch.del(Self::memory_lexical_key(id));
    }

    fn memory_lexical_key(id: &KOID) -> Vec<u8> {
        [b"memory-lexical-v1/".as_slice(), id.as_bytes()].concat()
    }

    pub(crate) fn put_memory_lexical(&self, batch: &mut WriteBatch, id: &KOID, bytes: Vec<u8>) {
        batch.put(Self::memory_lexical_key(id), bytes);
    }

    pub(crate) fn memory_lexical(&self, id: &KOID) -> KResult<Option<Vec<u8>>> {
        self.engine().get(&Self::memory_lexical_key(id))
    }

    fn memory_lexical_backfill_key(tenant: Option<&str>) -> Vec<u8> {
        let mut key = b"meta/memory-lexical-backfill-v1/".to_vec();
        match tenant {
            None => key.push(0),
            Some(tenant) => {
                key.push(1);
                key.extend_from_slice(tenant.as_bytes());
            }
        }
        key
    }

    pub(crate) fn memory_lexical_checkpoint(
        &self,
        tenant: Option<&str>,
    ) -> KResult<Option<Vec<u8>>> {
        self.engine()
            .get(&Self::memory_lexical_backfill_key(tenant))
    }

    pub(crate) fn put_memory_lexical_checkpoint(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        bytes: Vec<u8>,
    ) {
        batch.put(Self::memory_lexical_backfill_key(tenant), bytes);
    }

    /// Fetch canonical versions, writer receipts and lexical rows in a single storage batch.
    /// The caller still performs all object and property authorization checks.
    pub(crate) fn memory_index_records(
        &self,
        ids: &[KOID],
    ) -> KResult<Vec<(KnowledgeObject, usize, Option<Vec<u8>>)>> {
        let heads = self.get_heads_many(ids)?;
        let mut keys = Vec::new();
        for (id, head) in ids.iter().zip(heads) {
            if let Some((_, ts, state)) = head {
                if state != LifecycleState::Deleted {
                    keys.push(obj_key(id, ts));
                    keys.push([b"memory-evidence-writer-v1/".as_slice(), id.as_bytes()].concat());
                    keys.push(Self::memory_lexical_key(id));
                }
            }
        }
        let refs: Vec<_> = keys.iter().map(Vec::as_slice).collect();
        let mut values = self.engine().get_many(&refs)?.into_iter();
        let mut out = Vec::new();
        while let (Some(object), Some(writer), Some(lexical)) =
            (values.next(), values.next(), values.next())
        {
            if let Some(raw) = object {
                if writer.as_deref() == Some(&[1]) {
                    let size = raw.len();
                    out.push((codec::decode_ko_wire(&raw)?, size, lexical));
                }
            }
        }
        Ok(out)
    }

    pub fn source_schema_trust_version(&self, id: &KOID) -> KResult<Option<u64>> {
        let key = [P_SOURCE_AUTH, id.as_bytes()].concat();
        self.engine()
            .get(&key)?
            .map(|raw| {
                let bytes: [u8; 8] = raw
                    .try_into()
                    .map_err(|_| KError::Codec("invalid source schema provenance".into()))?;
                Ok(u64::from_be_bytes(bytes))
            })
            .transpose()
    }

    /// The first registration version written by the kernel's source registry writer. The key is
    /// stored atomically with the object version; older caller-created rows have no marker.
    pub fn source_registration_trust_version(&self, id: &KOID) -> KResult<Option<u64>> {
        self.engine()
            .get(&[P_SOURCE_REG_AUTH, id.as_bytes()].concat())?
            .map(|raw| {
                let bytes: [u8; 8] = raw
                    .try_into()
                    .map_err(|_| KError::Codec("invalid source registration provenance".into()))?;
                Ok(u64::from_be_bytes(bytes))
            })
            .transpose()
    }

    pub fn record_source_registration_trust(
        &self,
        batch: &mut WriteBatch,
        id: &KOID,
        version: u64,
    ) -> KResult<()> {
        if self.source_registration_trust_version(id)?.is_none() {
            batch.put(
                [P_SOURCE_REG_AUTH, id.as_bytes()].concat(),
                version.to_be_bytes().to_vec(),
            );
        }
        Ok(())
    }

    pub fn write_active_source_registration_index(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        id: &KOID,
        active: bool,
    ) {
        let key = [P_ACTIVE_SOURCE_REG, &tenant_tag(tenant), id.as_bytes()].concat();
        if active {
            batch.put(key, vec![]);
        } else {
            batch.del(key);
        }
    }

    pub fn active_source_registration_page(
        &self,
        tenant: Option<&str>,
        after: Option<&KOID>,
        limit: usize,
    ) -> KResult<TypePage> {
        let prefix = [P_ACTIVE_SOURCE_REG, &tenant_tag(tenant)].concat();
        let cursor = after.map(|id| [prefix.as_slice(), id.as_bytes()].concat());
        let page = page_koids(
            &prefix,
            self.engine().scan_page(&prefix, cursor.as_deref(), limit)?,
        );
        if page.koids.len() != page.examined {
            return Err(KError::Codec("invalid active source registry index".into()));
        }
        Ok(page)
    }

    pub fn source_registration_name_koid(
        &self,
        tenant: Option<&str>,
        name: &str,
    ) -> KResult<Option<KOID>> {
        let key = source_registration_name_key(&self.source_table_secret()?, tenant, name);
        self.engine()
            .get(&key)?
            .map(|raw| {
                let bytes: [u8; KOID_LEN] = raw
                    .try_into()
                    .map_err(|_| KError::Codec("invalid source registry name index".into()))?;
                Ok(KOID::from_bytes(bytes))
            })
            .transpose()
    }

    pub fn write_source_registration_name(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        name: &str,
        id: &KOID,
    ) -> KResult<()> {
        batch.put(
            source_registration_name_key(&self.source_table_secret()?, tenant, name),
            id.as_bytes().to_vec(),
        );
        Ok(())
    }

    pub fn record_source_schema_trust(
        &self,
        batch: &mut WriteBatch,
        id: &KOID,
        version: u64,
    ) -> KResult<()> {
        if self.source_schema_trust_version(id)?.is_none() {
            batch.put(
                [P_SOURCE_AUTH, id.as_bytes()].concat(),
                version.to_be_bytes().to_vec(),
            );
        }
        Ok(())
    }

    pub fn delete_source_schema_trust(&self, batch: &mut WriteBatch, id: &KOID) {
        batch.del([P_SOURCE_AUTH, id.as_bytes()].concat());
    }

    fn source_table_secret(&self) -> KResult<[u8; 32]> {
        let bytes = self
            .engine()
            .get(K_SOURCE_TABLE_SECRET)?
            .ok_or_else(|| KError::Store("source-table index secret is unavailable".into()))?;
        bytes
            .try_into()
            .map_err(|_| KError::Codec("invalid source-table index secret".into()))
    }

    // -----------------------------------------------------------------------
    // Relationship indexes (index-free adjacency over the same KV)
    // -----------------------------------------------------------------------

    /// Write both outbound and inbound index entries for one edge.
    /// Idempotent: same (src, rel_type, dst) key is a no-op at the KV level.
    pub fn write_rel_index(&self, batch: &mut WriteBatch, src: &KOID, rel_type: &str, dst: &KOID) {
        batch.put(rel_out_key(src, rel_type, dst), vec![]);
        batch.put(rel_in_key(dst, rel_type, src), vec![]);
    }

    /// Remove both outbound and inbound index entries for one edge.
    /// Idempotent: deleting an absent key is a no-op at the KV level.
    pub fn del_rel_index(&self, batch: &mut WriteBatch, src: &KOID, rel_type: &str, dst: &KOID) {
        batch.del(rel_out_key(src, rel_type, dst));
        batch.del(rel_in_key(dst, rel_type, src));
    }

    /// Scan outbound edges from `src`, optionally filtered by `rel_type`.
    /// Returns `(rel_type, target_koid)` pairs in key order.
    pub fn scan_outbound(
        &self,
        src: &KOID,
        rel_type: Option<&str>,
    ) -> KResult<Vec<(String, KOID)>> {
        let prefix = match rel_type {
            Some(rt) => rel_out_prefix_src_type(src, rt),
            None => rel_out_prefix_src(src),
        };
        let mut out = Vec::new();
        for (k, _v) in self.engine().scan(&prefix)? {
            let (_src, rt, dst) = decode_rel_out_key(&k)?;
            out.push((rt, dst));
        }
        Ok(out)
    }

    /// Scan inbound edges to `dst`, optionally filtered by `rel_type`.
    /// Returns `(rel_type, source_koid)` pairs in key order.
    pub fn scan_inbound(&self, dst: &KOID, rel_type: Option<&str>) -> KResult<Vec<(String, KOID)>> {
        let prefix = match rel_type {
            Some(rt) => rel_in_prefix_dst_type(dst, rt),
            None => rel_in_prefix_dst(dst),
        };
        let mut out = Vec::new();
        for (k, _v) in self.engine().scan(&prefix)? {
            let (_dst, rt, src) = decode_rel_in_key(&k)?;
            out.push((rt, src));
        }
        Ok(out)
    }

    fn review_decision_prefix(target: &KOID) -> Vec<u8> {
        let mut key = Vec::with_capacity(P_REVIEW_DECISION.len() + KOID_LEN + 1);
        key.extend_from_slice(P_REVIEW_DECISION);
        key.extend_from_slice(target.as_bytes());
        key.push(b'/');
        key
    }

    pub fn write_review_decision_index(
        &self,
        batch: &mut WriteBatch,
        target: &KOID,
        decided_at: i64,
        decision: &KOID,
    ) {
        let mut key = Self::review_decision_prefix(target);
        key.extend_from_slice(&((decided_at as u64) ^ (1u64 << 63)).to_be_bytes());
        key.extend_from_slice(decision.as_bytes());
        batch.put(key, vec![]);
    }

    pub fn latest_review_decision(&self, target: &KOID) -> KResult<Option<KOID>> {
        if !self.review_decision_index_marker()? {
            return Err(KError::Store(
                "review decision index is not built yet".into(),
            ));
        }
        let prefix = Self::review_decision_prefix(target);
        let mut at = prefix.clone();
        at.extend_from_slice(&[0xff; 8 + KOID_LEN]);
        let Some((key, _)) = self.engine().predecessor(&prefix, &at)? else {
            return Ok(None);
        };
        if key.len() != prefix.len() + 8 + KOID_LEN {
            return Err(KError::Codec(
                "review decision index key has wrong length".into(),
            ));
        }
        let mut bytes = [0u8; KOID_LEN];
        bytes.copy_from_slice(&key[key.len() - KOID_LEN..]);
        Ok(Some(KOID::from_bytes(bytes)))
    }

    pub fn review_decision_index_marker(&self) -> KResult<bool> {
        Ok(self.engine().get(K_REVIEW_DECISION_INDEX)?.is_some())
    }

    pub fn put_review_decision_index_marker(&self, batch: &mut WriteBatch) {
        batch.put(K_REVIEW_DECISION_INDEX.to_vec(), vec![]);
    }

    // -----------------------------------------------------------------------
    // Type index (R9: scoped scans)
    // -----------------------------------------------------------------------

    /// Put the `type/<type_name>/<koid>` entry and its tenant's `ttype/` entry. Idempotent at
    /// the KV level.
    pub fn write_type_index(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        type_name: &str,
        koid: &KOID,
    ) {
        // P5-M7: catalog rows are the database's own metadata, not user data
        // — never derived-index them (mirrors Kernel::list_types and the
        // scheduler maintainer's apply_batch guard).
        if crate::catalog::is_catalog_type(type_name) {
            return;
        }
        batch.put(type_key(type_name, koid), vec![]);
        batch.put(ttype_key(tenant, type_name, koid), vec![]);
    }

    /// Remove both type-index entries of one (tenant, type) pair (used on Erase; Tombstone
    /// keeps the head so the entries stay and are filtered by the Deleted-state check).
    pub fn delete_type_index(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        type_name: &str,
        koid: &KOID,
    ) {
        batch.del(type_key(type_name, koid));
        batch.del(ttype_key(tenant, type_name, koid));
    }

    fn mcp_lookup_keys(&self, ko: &KnowledgeObject) -> KResult<Vec<Vec<u8>>> {
        if ko.lifecycle.state == LifecycleState::Deleted {
            return Ok(Vec::new());
        }
        let prefixes = match ko.metadata.type_name.as_str() {
            "Memory" => {
                let Some(Value::Text(name)) = ko.properties.get("name") else {
                    return Ok(Vec::new());
                };
                let secret = self.source_table_secret()?;
                let tenant = ko.metadata.tenant.as_deref();
                vec![
                    memory_name_prefix(&secret, tenant, name, None),
                    memory_name_prefix(&secret, tenant, name, Some(&ko.security.owner)),
                ]
            }
            "aikoql:conflict" if matches!(ko.extensions.get("resolution"), Some(Value::Text(r)) if r == "unresolved") => {
                ["claim_a", "claim_b"]
                    .into_iter()
                    .filter_map(|field| match ko.properties.get(field) {
                        Some(Value::Text(claim)) => KOID::from_hex(claim)
                            .ok()
                            .map(|id| conflict_claim_prefix(&id)),
                        _ => None,
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        Ok(prefixes
            .into_iter()
            .map(|mut p| {
                p.extend_from_slice(ko.koid.as_bytes());
                p
            })
            .collect())
    }

    pub(crate) fn update_mcp_lookup(
        &self,
        batch: &mut WriteBatch,
        previous: Option<&KnowledgeObject>,
        next: Option<&KnowledgeObject>,
    ) -> KResult<()> {
        let keys = |head| match head {
            Some(ko) => self.mcp_lookup_keys(ko),
            None => Ok(Vec::new()),
        };
        let old = keys(previous)?;
        let new = keys(next)?;
        for key in old.iter().filter(|key| !new.contains(key)) {
            batch.del(key.clone());
        }
        for key in new.into_iter().filter(|key| !old.contains(key)) {
            batch.put(key, vec![]);
        }
        Ok(())
    }

    fn mcp_lookup_is_current(&self, journal: Option<&[u8]>) -> KResult<bool> {
        Ok(self.engine().get(K_MCP_LOOKUP)?.as_deref() == Some(journal.unwrap_or_default()))
    }

    pub(crate) fn advance_mcp_lookup(
        &self,
        batch: &mut WriteBatch,
        previous: Option<&[u8]>,
    ) -> KResult<()> {
        if self.mcp_lookup_is_current(previous)? {
            if let Some((_, journal)) = batch.puts.iter().rev().find(|(key, _)| key == K_JOURNAL) {
                batch.put(K_MCP_LOOKUP.to_vec(), journal.clone());
            }
        }
        Ok(())
    }

    pub(crate) fn backfill_mcp_lookup(&self) -> KResult<()> {
        let journal = self.engine().get(K_JOURNAL)?;
        if self.mcp_lookup_is_current(journal.as_deref())? {
            return Ok(());
        }
        let mut batch = WriteBatch::new();
        batch.del(K_MCP_LOOKUP.to_vec());
        self.write_batch(&batch)?;
        loop {
            let entries = self.engine().scan_page(P_MCP_LOOKUP, None, BACKFILL_PAGE)?;
            if entries.is_empty() {
                break;
            }
            let mut batch = WriteBatch::new();
            for (key, _) in entries {
                batch.del(key);
            }
            self.write_batch(&batch)?;
        }
        for kind in ["Memory", "aikoql:conflict"] {
            let mut cursor = None;
            loop {
                let page = self.scan_type_page(kind, cursor.as_deref(), BACKFILL_PAGE)?;
                if page.examined == 0 {
                    break;
                }
                let mut batch = WriteBatch::new();
                for id in page.koids {
                    if let Some((_, ts, _)) = self.get_head(&id)? {
                        if let Some(ko) = self.get_object_version(&id, ts)? {
                            self.update_mcp_lookup(&mut batch, None, Some(&ko))?;
                        }
                    }
                }
                self.write_batch(&batch)?;
                cursor = page.last;
            }
        }
        let mut batch = WriteBatch::new();
        batch.put(K_MCP_LOOKUP.to_vec(), journal.unwrap_or_default());
        self.write_batch(&batch)
    }

    fn scan_mcp_lookup(
        &self,
        prefixes: impl FnOnce() -> KResult<Vec<Vec<u8>>>,
    ) -> KResult<Option<Vec<KOID>>> {
        let journal = self.engine().get(K_JOURNAL)?;
        if !self.mcp_lookup_is_current(journal.as_deref())? {
            return Ok(None);
        }
        let mut ids = Vec::new();
        for prefix in prefixes()? {
            ids.extend(Self::type_scan_koids(&prefix, self.engine().scan(&prefix)?));
        }
        if self.engine().get(K_JOURNAL)? != journal {
            return Ok(None);
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(Some(ids))
    }

    pub(crate) fn memory_name_candidates(
        &self,
        tenant: Option<&str>,
        name: &str,
        owner: Option<&str>,
    ) -> KResult<Option<Vec<KOID>>> {
        self.scan_mcp_lookup(|| {
            Ok(vec![memory_name_prefix(
                &self.source_table_secret()?,
                tenant,
                name,
                owner,
            )])
        })
    }

    pub(crate) fn conflict_candidates(&self, claims: &[KOID]) -> KResult<Option<Vec<KOID>>> {
        self.scan_mcp_lookup(|| Ok(claims.iter().map(conflict_claim_prefix).collect()))
    }

    /// KOIDs indexed under `type_name`, in koid order.
    pub fn scan_type(&self, type_name: &str) -> KResult<Vec<KOID>> {
        let prefix = type_prefix(type_name);
        let rows = self.engine().scan(&prefix)?;
        Ok(Self::type_scan_koids(&prefix, rows))
    }

    pub(crate) fn scan_type_limit(&self, type_name: &str, limit: usize) -> KResult<Vec<KOID>> {
        let prefix = type_prefix(type_name);
        let rows = self.engine().scan_limit(&prefix, limit)?;
        Ok(Self::type_scan_koids(&prefix, rows))
    }

    fn type_scan_koids(prefix: &[u8], rows: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<KOID> {
        let mut out = Vec::new();
        for (k, _v) in rows {
            if k.len() != prefix.len() + KOID_LEN {
                continue;
            }
            let mut kb = [0u8; KOID_LEN];
            kb.copy_from_slice(&k[prefix.len()..]);
            out.push(KOID(kb));
        }
        out
    }

    /// One page of the type index of `type_name`: at most `limit` index
    /// entries after the cursor `after` (a page's `last`), never more.
    pub fn scan_type_page(
        &self,
        type_name: &str,
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<TypePage> {
        let prefix = type_prefix(type_name);
        let rows = self.engine().scan_page(&prefix, after, limit)?;
        Ok(page_koids(&prefix, rows))
    }

    /// Refuse a tenant-index read while the index is not built: a store from before it existed
    /// on a standby, or a backup restored in place from before the backfill.
    fn tenant_index_built(&self) -> KResult<()> {
        if self.engine().get(K_TENANT_TYPE_INDEX)?.is_none() {
            return Err(KError::Store(
                "the tenant type index is not built yet; reopen the store on a primary".into(),
            ));
        }
        Ok(())
    }

    /// `scan_type_page` over `tenant`'s entries only (`None`: untenanted objects only).
    pub fn scan_tenant_type_page(
        &self,
        tenant: Option<&str>,
        type_name: &str,
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<TypePage> {
        self.tenant_index_built()?;
        let prefix = ttype_prefix(tenant, type_name);
        let rows = self.engine().scan_page(&prefix, after, limit)?;
        Ok(page_koids(&prefix, rows))
    }

    /// One exact tenant/type page with a KOID cursor. The caller cannot supply a raw
    /// index key from another tenant or type as the continuation point.
    pub fn scan_tenant_type_page_after_koid(
        &self,
        tenant: Option<&str>,
        type_name: &str,
        after: Option<&KOID>,
        limit: usize,
    ) -> KResult<TypePage> {
        let cursor = after.map(|id| ttype_key(tenant, type_name, id));
        let page = self.scan_tenant_type_page(tenant, type_name, cursor.as_deref(), limit)?;
        if page.koids.len() != page.examined {
            return Err(KError::Codec("invalid tenant type index entry".into()));
        }
        Ok(page)
    }

    pub fn write_source_table_index(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        source: &str,
        id: &KOID,
    ) -> KResult<()> {
        let secret = self.source_table_secret()?;
        batch.put(source_table_key(&secret, tenant, source, id), vec![]);
        Ok(())
    }

    pub fn delete_source_table_index(
        &self,
        batch: &mut WriteBatch,
        tenant: Option<&str>,
        source: &str,
        id: &KOID,
    ) -> KResult<()> {
        let secret = self.source_table_secret()?;
        batch.del(source_table_key(&secret, tenant, source, id));
        Ok(())
    }

    /// Reads only one configured source's entries and refuses an unbuilt index on a standby.
    pub fn source_table_index_built(&self) -> KResult<bool> {
        Ok(self.engine().get(K_SOURCE_TABLE_INDEX)?.is_some())
    }

    pub fn scan_source_table_page(
        &self,
        tenant: Option<&str>,
        source: &str,
        after: Option<&KOID>,
        limit: usize,
    ) -> KResult<TypePage> {
        if !self.source_table_index_built()? {
            return Err(KError::Store(
                "the source-table index is not built yet; reopen the store on a primary".into(),
            ));
        }
        let secret = self.source_table_secret()?;
        let prefix = source_table_prefix(&secret, tenant, source);
        let cursor = after.map(|id| source_table_key(&secret, tenant, source, id));
        let rows = self.engine().scan_page(&prefix, cursor.as_deref(), limit)?;
        let page = page_koids(&prefix, rows);
        if page.koids.len() != page.examined {
            return Err(KError::Codec("invalid source-table index entry".into()));
        }
        Ok(page)
    }

    /// `scan_type` over `tenant`'s entries only.
    pub fn scan_tenant_type(&self, tenant: Option<&str>, type_name: &str) -> KResult<Vec<KOID>> {
        self.tenant_index_built()?;
        let prefix = ttype_prefix(tenant, type_name);
        Ok(page_koids(&prefix, self.engine().scan(&prefix)?).koids)
    }

    /// Whether `tenant`'s index holds `koid` under `type_name`: one point read.
    pub fn tenant_type_contains(
        &self,
        tenant: Option<&str>,
        type_name: &str,
        koid: &KOID,
    ) -> KResult<bool> {
        self.tenant_index_built()?;
        Ok(self
            .engine()
            .get(&ttype_key(tenant, type_name, koid))?
            .is_some())
    }

    /// Build the tenant index once on a store from before it existed: every (tenant, type) of
    /// every kept version, as the writers leave them. Heads are read a page at a time and each
    /// page is its own batch of idempotent puts; the marker goes last, so a backfill cut short
    /// is redone whole on the next open and a read never trusts a partial index.
    pub fn backfill_tenant_type_index(&self) -> KResult<usize> {
        if self.engine().get(K_TENANT_TYPE_INDEX)?.is_some() {
            return Ok(0);
        }
        let mut indexed = 0usize;
        let mut after: Option<Vec<u8>> = None;
        loop {
            let heads = self
                .engine()
                .scan_page(P_HEAD, after.as_deref(), BACKFILL_PAGE)?;
            let Some((last, _)) = heads.last() else {
                break;
            };
            after = Some(last.clone());
            let mut batch = WriteBatch::new();
            for (hk, _hb) in &heads {
                if hk.len() < P_HEAD.len() + KOID_LEN {
                    continue;
                }
                let mut kb = [0u8; KOID_LEN];
                kb.copy_from_slice(&hk[P_HEAD.len()..P_HEAD.len() + KOID_LEN]);
                let koid = KOID(kb);
                for (_ts, v) in self.scan_object_versions(&koid)? {
                    if !crate::catalog::is_catalog_type(&v.metadata.type_name) {
                        batch.put(
                            ttype_key(v.metadata.tenant.as_deref(), &v.metadata.type_name, &koid),
                            vec![],
                        );
                    }
                }
                indexed += 1;
            }
            if !batch.is_empty() {
                self.write_batch(&batch)?;
            }
        }
        let mut batch = WriteBatch::new();
        batch.put(K_TENANT_TYPE_INDEX.to_vec(), vec![]);
        self.write_batch(&batch)?;
        Ok(indexed)
    }

    /// Whether the one-time type-index backfill has run on this database.
    pub fn type_index_marker(&self) -> KResult<bool> {
        Ok(self.engine().get(K_TYPE_INDEX)?.is_some())
    }

    pub fn put_type_index_marker(&self, batch: &mut WriteBatch) {
        batch.put(K_TYPE_INDEX.to_vec(), vec![]);
    }

    /// KSE-10: rebuild all derived indexes (relo/reli/type) from canonical
    /// state. The ko/ heads are the authority; every derived row is
    /// recomputed as their exact image (a type row for every type any kept
    /// version of a head had, so an index walk at an earlier snapshot keeps
    /// its members) and the symmetric difference is
    /// applied in ONE batch (disjoint put/del key sets, so the engine's
    /// puts-before-dels order cannot cross a del with a put).
    /// ponytail: derived-index-sized memory for the two key sets — rebuild is a
    /// repair op, not a hot path.
    pub fn rebuild_derived_indexes(&self) -> KResult<DerivedIndexRebuild> {
        let mut old: HashSet<Vec<u8>> = HashSet::new();
        let mut removed_invalid = 0usize;
        for (key, _v) in self.engine().scan(P_REL_OUT)? {
            if decode_rel_out_key(&key).is_err() {
                removed_invalid += 1;
            }
            old.insert(key);
        }
        for (key, _v) in self.engine().scan(P_REL_IN)? {
            if decode_rel_in_key(&key).is_err() {
                removed_invalid += 1;
            }
            old.insert(key);
        }
        for (key, _v) in self.engine().scan(P_TYPE)? {
            if key.len() < P_TYPE.len() + 1 + KOID_LEN {
                removed_invalid += 1;
            }
            old.insert(key);
        }
        for (key, _v) in self.engine().scan(P_TTYPE)? {
            if key.len() < P_TTYPE.len() + 17 + 4 + KOID_LEN {
                removed_invalid += 1;
            }
            old.insert(key);
        }

        let mut new: HashSet<Vec<u8>> = HashSet::new();
        let mut relo_rows = 0usize;
        let mut reli_rows = 0usize;
        let mut type_rows = 0usize;
        let heads = self.scan_heads()?;
        let heads_scanned = heads.len();
        let live: HashSet<KOID> = heads.iter().map(|h| h.0).collect();
        for (koid, _version, ts, _state) in heads {
            let Some(ko) = self.get_object_version(&koid, ts)? else {
                continue; // head without a version row — canonical corruption, not derivable
            };
            for rel in &ko.relationships {
                // AK-7: as the writers do, an edge to an erased record (no head, a tombstone) is not indexed
                if !live.contains(&rel.target) && self.get_tombstone(&rel.target)?.is_some() {
                    continue;
                }
                let (src, dst) = match rel.direction {
                    Direction::Outbound => (koid, rel.target),
                    Direction::Inbound => (rel.target, koid),
                };
                new.insert(rel_out_key(&src, &rel.rel_type, &dst));
                new.insert(rel_in_key(&dst, &rel.rel_type, &src));
                relo_rows += 1;
                reli_rows += 1;
            }
            // P5-M7: the catalog KO's head is canonical state (heads_scanned
            // counts it) but derives no user-facing rows — same guard as
            // write_type_index.
            if crate::catalog::is_catalog_type(&ko.metadata.type_name) {
                continue;
            }
            // every type a kept version had, as the writers leave them: a reader at a snapshot
            // walks the index live and finds an object re-typed since under its old type (readers
            // re-check the type of the version they read, so an older type's entry is harmless)
            for (_ts, v) in self.scan_object_versions(&koid)? {
                if crate::catalog::is_catalog_type(&v.metadata.type_name) {
                    continue;
                }
                if new.insert(type_key(&v.metadata.type_name, &koid)) {
                    type_rows += 1;
                }
                new.insert(ttype_key(
                    v.metadata.tenant.as_deref(),
                    &v.metadata.type_name,
                    &koid,
                ));
            }
        }

        let removed = old.difference(&new).count();
        let mut batch = WriteBatch::new();
        for key in old.difference(&new) {
            batch.del(key.clone());
        }
        for key in new.difference(&old) {
            batch.put(key.clone(), vec![]);
        }
        // the rebuilt tenant index is exact: mark it built in the same batch
        batch.put(K_TENANT_TYPE_INDEX.to_vec(), vec![]);
        self.write_batch(&batch)?;
        Ok(DerivedIndexRebuild {
            heads_scanned,
            relo_rows,
            reli_rows,
            type_rows,
            removed_stale: removed - removed_invalid,
            removed_invalid,
        })
    }

    // -----------------------------------------------------------------------
    // Schemas (REC-002: persisted so backup/restore preserves constraints)
    // -----------------------------------------------------------------------

    /// Reserved key prefix for schema rows. ASCII — cannot collide with
    /// hash-keyed object rows or the other reserved ASCII markers.
    pub const K_SCHEMA_PREFIX: &[u8] = b"sys/schema/";

    pub fn put_schema_row(&self, batch: &mut WriteBatch, type_name: &str, bytes: &[u8]) {
        batch.put(
            [Self::K_SCHEMA_PREFIX, type_name.as_bytes()].concat(),
            bytes.to_vec(),
        );
    }

    pub(crate) fn schema_row(&self, type_name: &str) -> KResult<Option<Vec<u8>>> {
        self.engine()
            .get(&[Self::K_SCHEMA_PREFIX, type_name.as_bytes()].concat())
    }

    /// All persisted schema rows as (type_name, encoded bytes), key order.
    pub fn schema_rows(&self) -> KResult<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        for (k, v) in self.engine().scan(Self::K_SCHEMA_PREFIX)? {
            if k.len() <= Self::K_SCHEMA_PREFIX.len() {
                continue;
            }
            let name = String::from_utf8(k[Self::K_SCHEMA_PREFIX.len()..].to_vec())
                .map_err(|_| KError::Codec("schema row key bad utf-8".into()))?;
            out.push((name, v));
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Transaction outcomes (P5-M10: the outcome row rides the SAME engine
    // batch as the writes, so a retry after any crash re-reads it)
    // -----------------------------------------------------------------------

    /// Reserved key prefix for transaction outcome rows. ASCII — same
    /// no-collision argument as `K_SCHEMA_PREFIX`.
    pub const K_TXN_PREFIX: &[u8] = b"sys/txn/";

    pub fn put_txn_record(&self, batch: &mut WriteBatch, txn_id: &str, bytes: &[u8]) {
        let mut key = Vec::with_capacity(Self::K_TXN_PREFIX.len() + txn_id.len());
        key.extend_from_slice(Self::K_TXN_PREFIX);
        key.extend_from_slice(txn_id.as_bytes());
        batch.put(key, bytes.to_vec());
    }

    /// The recorded outcome of `txn_id`, if the transaction ever committed.
    pub fn txn_record(&self, txn_id: &str) -> KResult<Option<Vec<u8>>> {
        let mut key = Vec::with_capacity(Self::K_TXN_PREFIX.len() + txn_id.len());
        key.extend_from_slice(Self::K_TXN_PREFIX);
        key.extend_from_slice(txn_id.as_bytes());
        self.engine().get(&key)
    }

    // -----------------------------------------------------------------------
    // Journal
    // -----------------------------------------------------------------------

    pub fn current_seq(&self) -> KResult<u64> {
        match self.engine().get(K_JOURNAL)? {
            Some(b) => {
                let (seq, _, _) = decode_journal(&b)?;
                Ok(seq)
            }
            None => Ok(0),
        }
    }

    pub fn journal_head(&self) -> KResult<Option<(u64, [u8; 32], u64)>> {
        match self.engine().get(K_JOURNAL)? {
            Some(b) => Ok(Some(decode_journal(&b)?)),
            None => Ok(None),
        }
    }

    pub fn put_journal(&self, batch: &mut WriteBatch, seq: u64, audit: [u8; 32], last_ts: u64) {
        batch.put(K_JOURNAL.to_vec(), encode_journal(seq, audit, last_ts));
    }

    pub(crate) fn journal_predecessor(
        &self,
        expected_seq: u64,
        expected_audit: [u8; 32],
    ) -> KResult<Option<Vec<u8>>> {
        let row = self.engine().get(K_JOURNAL)?;
        let (seq, audit, _) = match row.as_deref() {
            Some(bytes) => decode_journal(bytes)?,
            None => (0, [0; 32], 0),
        };
        if (seq, audit) != (expected_seq, expected_audit) {
            return Err(KError::Store(
                "journal does not match the writer's head".into(),
            ));
        }
        Ok(row)
    }

    pub(crate) fn batch_journal_committed(
        &self,
        batch: &WriteBatch,
        previous: Option<&[u8]>,
    ) -> KResult<bool> {
        let expected = batch
            .puts
            .iter()
            .rev()
            .find(|(key, _)| key == K_JOURNAL)
            .map(|(_, value)| value)
            .ok_or_else(|| KError::Store("commit lacks a journal row".into()))?;
        let current = self.engine().get(K_JOURNAL)?;
        if current.as_ref() == Some(expected) {
            Ok(true)
        } else if current.as_deref() == previous {
            Ok(false)
        } else {
            Err(KError::Store("unexpected journal after commit".into()))
        }
    }

    // -----------------------------------------------------------------------
    // Objects / heads
    // -----------------------------------------------------------------------

    pub fn get_object_version(
        &self,
        koid: &KOID,
        commit_ts: u64,
    ) -> KResult<Option<KnowledgeObject>> {
        if let Some(c) = &self.cache {
            if let Some(ko) = c.get_object(koid, commit_ts) {
                return Ok(Some(ko));
            }
        }
        let res = match self.engine().get(&obj_key(koid, commit_ts))? {
            Some(b) => Some(codec::decode_ko_wire(&b)?),
            None => None,
        };
        if let Some(ko) = &res {
            if let Some(c) = &self.cache {
                c.put_object(koid, commit_ts, ko);
            }
        }
        Ok(res)
    }

    pub fn get_head(&self, koid: &KOID) -> KResult<Option<(u64, u64, LifecycleState)>> {
        if let Some(c) = &self.cache {
            if let Some(head) = c.get_head(koid) {
                return Ok(Some(head));
            }
        }
        let res = match self.engine().get(&head_key(koid))? {
            Some(b) => Some(decode_head(&b)?),
            None => None,
        };
        if let Some((version, ts, state)) = res {
            if let Some(c) = &self.cache {
                c.put_head(koid, version, ts, state);
            }
            Ok(Some((version, ts, state)))
        } else {
            Ok(None)
        }
    }

    /// SE2-M25 — batch head resolution, cache-aware parity with `get_head`:
    /// cache hits answer in place, misses go through one engine `get_many`.
    pub fn get_heads_many(
        &self,
        koids: &[KOID],
    ) -> KResult<Vec<Option<(u64, u64, LifecycleState)>>> {
        let mut out: Vec<Option<(u64, u64, LifecycleState)>> = vec![None; koids.len()];
        let mut misses: Vec<(usize, Vec<u8>)> = Vec::with_capacity(koids.len());
        for (i, koid) in koids.iter().enumerate() {
            if let Some(c) = &self.cache {
                if let Some(head) = c.get_head(koid) {
                    out[i] = Some(head);
                    continue;
                }
            }
            misses.push((i, head_key(koid)));
        }
        if misses.is_empty() {
            return Ok(out);
        }
        let keys: Vec<&[u8]> = misses.iter().map(|(_, k)| k.as_slice()).collect();
        let results = self.engine().get_many(&keys)?;
        for ((i, _), res) in misses.into_iter().zip(results) {
            if let Some(b) = res {
                let head = decode_head(&b)?;
                if let Some(c) = &self.cache {
                    c.put_head(&koids[i], head.0, head.1, head.2);
                }
                out[i] = Some(head);
            }
        }
        Ok(out)
    }

    /// SE2-M25 — batch object-version loads, cache-aware parity with
    /// `get_object_version`: cache hits answer in place, misses go through
    /// one engine `get_many`.
    pub fn get_object_versions_many(
        &self,
        koids_and_ts: &[(KOID, u64)],
    ) -> KResult<Vec<Option<KnowledgeObject>>> {
        let mut out: Vec<Option<KnowledgeObject>> = vec![None; koids_and_ts.len()];
        let mut misses: Vec<(usize, Vec<u8>)> = Vec::with_capacity(koids_and_ts.len());
        for (i, (koid, ts)) in koids_and_ts.iter().enumerate() {
            if let Some(c) = &self.cache {
                if let Some(ko) = c.get_object(koid, *ts) {
                    out[i] = Some(ko);
                    continue;
                }
            }
            misses.push((i, obj_key(koid, *ts)));
        }
        if misses.is_empty() {
            return Ok(out);
        }
        let keys: Vec<&[u8]> = misses.iter().map(|(_, k)| k.as_slice()).collect();
        let results = self.engine().get_many(&keys)?;
        for ((i, _), res) in misses.into_iter().zip(results) {
            if let Some(b) = res {
                let ko = codec::decode_ko_wire(&b)?;
                if let Some(c) = &self.cache {
                    c.put_object(&koids_and_ts[i].0, koids_and_ts[i].1, &ko);
                }
                out[i] = Some(ko);
            }
        }
        Ok(out)
    }

    /// P4-M4 — bounded predecessor lookup (TDD-KERNEL-002): the newest
    /// version committed at or before `snap_ts`, via the engine's
    /// `predecessor` seek — never a fetch-all-versions scan. One row in,
    /// one row out.
    pub fn get_version_at(
        &self,
        koid: &KOID,
        snap_ts: u64,
    ) -> KResult<Option<(u64, KnowledgeObject)>> {
        let at = obj_key(koid, snap_ts);
        if let Some((k, v)) = self.engine().predecessor(&obj_prefix(koid), &at)? {
            let ts_bytes = &k[k.len() - 8..];
            let mut ts = [0u8; 8];
            ts.copy_from_slice(ts_bytes);
            return Ok(Some((u64::from_be_bytes(ts), codec::decode_ko_wire(&v)?)));
        }
        Ok(None)
    }

    pub fn get_object_at(&self, koid: &KOID, snap_ts: u64) -> KResult<Option<KnowledgeObject>> {
        Ok(self.get_version_at(koid, snap_ts)?.map(|(_, ko)| ko))
    }

    /// P5-M16 — the slim read behind vector recall: the same predecessor
    /// walk as `get_version_at`, but only the scoring-relevant fields are
    /// decoded out of the wire blob (the body after the 8-byte header).
    /// `required` limits property decoding to the filter keys the query
    /// asks for; everything else is skipped, never decoded.
    pub(crate) fn get_object_scoring(
        &self,
        koid: &KOID,
        snap_ts: u64,
        required: &[String],
    ) -> KResult<Option<ScoringRecord>> {
        let at = obj_key(koid, snap_ts);
        if let Some((_, v)) = self.engine().predecessor(&obj_prefix(koid), &at)? {
            if v.len() < 8 {
                return Err(KError::Codec(format!(
                    "scoring blob for {} under 8 bytes",
                    koid
                )));
            }
            return Ok(Some(codec::decode_ko_scoring(&v[8..], required)?));
        }
        Ok(None)
    }

    pub fn put_object_version(
        &self,
        batch: &mut WriteBatch,
        koid: &KOID,
        commit_ts: u64,
        ko: &KnowledgeObject,
    ) {
        batch.put(obj_key(koid, commit_ts), codec::encode_ko_wire(ko));
        if let Some(c) = &self.cache {
            c.delete_object(koid, commit_ts);
        }
    }

    pub fn delete_object_version(&self, batch: &mut WriteBatch, koid: &KOID, commit_ts: u64) {
        batch.del(obj_key(koid, commit_ts));
        if let Some(c) = &self.cache {
            c.delete_object(koid, commit_ts);
        }
    }

    pub fn put_head(
        &self,
        batch: &mut WriteBatch,
        koid: &KOID,
        version: u64,
        commit_ts: u64,
        state: LifecycleState,
    ) {
        batch.put(head_key(koid), encode_head(version, commit_ts, state));
        if let Some(c) = &self.cache {
            c.delete_head(koid);
        }
    }

    pub fn delete_head(&self, batch: &mut WriteBatch, koid: &KOID) {
        batch.del(head_key(koid));
        if let Some(c) = &self.cache {
            c.delete_head(koid);
        }
    }

    pub fn scan_heads(&self) -> KResult<Vec<(KOID, u64, u64, LifecycleState)>> {
        let mut out = Vec::new();
        for (hk, hb) in self.engine().scan(P_HEAD)? {
            if hk.len() < P_HEAD.len() + KOID_LEN {
                continue;
            }
            let mut kb = [0u8; KOID_LEN];
            kb.copy_from_slice(&hk[P_HEAD.len()..P_HEAD.len() + KOID_LEN]);
            let koid = KOID(kb);
            let (version, ts, state) = decode_head(&hb)?;
            out.push((koid, version, ts, state));
        }
        Ok(out)
    }

    /// Reconcile the current auth heads before admitting a primary. Older
    /// writers did not maintain these pointers, so no persisted marker can
    /// certify them after reopening a store.
    pub(crate) fn prepare_auth_heads(&mut self) -> KResult<()> {
        let objects = self.authorization_objects()?;
        let mut current = BTreeMap::new();
        current.insert(P_AUTH_HEAD.to_vec(), Self::auth_manifest(objects.iter()));
        for ko in objects {
            current.insert(Self::auth_head_key(&ko.koid), encode_auth_pin(&ko));
        }
        let mut batch = WriteBatch::new();
        for (key, value) in self.engine().scan(P_AUTH_HEAD)? {
            match current.remove(&key) {
                Some(ts) if ts != value => batch.put(key, ts),
                Some(_) => (),
                None => batch.del(key),
            }
        }
        for (key, ts) in current {
            batch.put(key, ts);
        }
        if !batch.is_empty() {
            self.write_batch(&batch)?;
        }
        self.auth_heads_ready = true;
        Ok(())
    }

    fn auth_manifest<'a>(objects: impl IntoIterator<Item = &'a KnowledgeObject>) -> Vec<u8> {
        auth_inventory_digest(
            objects
                .into_iter()
                .map(|ko| (ko.koid, ko.version, ko.commit_ts)),
        )
        .to_vec()
    }

    pub(crate) fn put_auth_manifest<'a>(
        &self,
        batch: &mut WriteBatch,
        objects: impl IntoIterator<Item = &'a KnowledgeObject>,
    ) {
        // The manifest sorts first and travels with the pointers in one scan and one commit.
        batch.put(P_AUTH_HEAD.to_vec(), Self::auth_manifest(objects));
    }

    fn auth_head_key(koid: &KOID) -> Vec<u8> {
        [P_AUTH_HEAD, koid.as_bytes()].concat()
    }

    pub(crate) fn put_auth_head(&self, batch: &mut WriteBatch, ko: &KnowledgeObject) {
        batch.put(Self::auth_head_key(&ko.koid), encode_auth_pin(ko));
    }

    pub(crate) fn delete_auth_head(&self, batch: &mut WriteBatch, koid: &KOID) {
        batch.del(Self::auth_head_key(koid));
    }

    /// The pointer scan selects one storage view. A later update leaves
    /// its selected version readable; only a concurrent erase can remove it.
    pub(crate) fn authorization_objects(&self) -> KResult<Vec<KnowledgeObject>> {
        use crate::security::auth::{is_auth_type, MISSING_HEAD_VERSION};

        // Uncached reads are required even on a standby whose store advances
        // independently of the repository cache.
        let repo = Self::new(Arc::clone(&self.engine));
        if !self.auth_heads_ready {
            for _ in 0..8 {
                let journal = repo.journal_head()?;
                let mut objects = Vec::new();
                let mut failure = None;
                for (id, version, ts, state) in repo.scan_heads()? {
                    if state == LifecycleState::Deleted {
                        continue;
                    }
                    match repo.get_object_version(&id, ts)? {
                        Some(ko)
                            if ko.koid == id
                                && ko.version == version
                                && ko.commit_ts == ts
                                && ko.lifecycle.state == state =>
                        {
                            if is_auth_type(&ko.metadata.type_name) {
                                objects.push(ko);
                            }
                        }
                        value => {
                            failure = Some(if value.is_none() {
                                MISSING_HEAD_VERSION
                            } else {
                                "invalid canonical authorization head version"
                            });
                            break;
                        }
                    }
                }
                if repo.journal_head()? == journal {
                    return match failure {
                        Some(reason) => Err(KError::Store(reason.into())),
                        None => Ok(objects),
                    };
                }
            }
            return Err(KError::Retryable(
                "authorization changed during load".into(),
            ));
        }

        let mut rows = self.engine().scan(P_AUTH_HEAD)?;
        let mut failure = MISSING_HEAD_VERSION;
        for attempt in 1..=8 {
            let Some(((key, manifest), entries)) = rows.split_first() else {
                return Err(KError::Store("authorization pin inventory mismatch".into()));
            };
            if key != P_AUTH_HEAD {
                return Err(KError::Store("authorization pin inventory mismatch".into()));
            }
            if manifest.len() != 32 {
                return Err(KError::Codec(
                    "invalid authorization inventory digest".into(),
                ));
            }
            let pins = entries
                .iter()
                .map(|(key, value)| {
                    let id = key
                        .strip_prefix(P_AUTH_HEAD)
                        .and_then(|id| id.try_into().ok())
                        .ok_or_else(|| KError::Codec("invalid authorization head key".into()))?;
                    let ([version, ts], []) = value.as_chunks::<8>() else {
                        return Err(KError::Codec("invalid authorization head version".into()));
                    };
                    Ok((
                        (KOID(id), u64::from_be_bytes(*ts)),
                        u64::from_be_bytes(*version),
                    ))
                })
                .collect::<KResult<Vec<_>>>()?;
            let observed =
                auth_inventory_digest(pins.iter().map(|&((id, ts), version)| (id, version, ts)));
            if manifest.as_slice() != observed {
                return Err(KError::Store("authorization pin inventory mismatch".into()));
            }
            let keys: Vec<_> = pins.iter().map(|(key, _)| *key).collect();
            let versions = repo.get_object_versions_many(&keys)?;
            let mut objects = Vec::with_capacity(pins.len());
            for (((id, ts), expected_version), version) in pins.into_iter().zip(versions) {
                let Some(ko) = version else {
                    failure = MISSING_HEAD_VERSION;
                    break;
                };
                if ko.koid != id
                    || ko.commit_ts != ts
                    || ko.version != expected_version
                    || ko.lifecycle.state == LifecycleState::Deleted
                    || !is_auth_type(&ko.metadata.type_name)
                {
                    failure = "invalid authorization head version";
                    break;
                }
                objects.push(ko);
            }
            if objects.len() == entries.len() {
                return Ok(objects);
            }
            if attempt == 8 {
                break;
            }
            let next = self.engine().scan(P_AUTH_HEAD)?;
            if next == rows {
                break;
            }
            rows = next;
        }
        Err(KError::Store(failure.into()))
    }

    pub fn scan_object_versions(&self, koid: &KOID) -> KResult<Vec<(u64, KnowledgeObject)>> {
        let mut out = Vec::new();
        for (k, v) in self.engine().scan(&obj_prefix(koid))? {
            let ts_bytes = &k[k.len() - 8..];
            let mut ts = [0u8; 8];
            ts.copy_from_slice(ts_bytes);
            out.push((u64::from_be_bytes(ts), codec::decode_ko_wire(&v)?));
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    pub fn put_event(&self, batch: &mut WriteBatch, seq: u64, ke: &KnowledgeEvent) {
        batch.put(ke_key(seq), codec::encode_ke(ke));
        if let (Some(_), Some(text)) = (&ke.note_hash, &ke.note) {
            batch.put(kn_key(seq), text.as_bytes().to_vec());
        }
    }

    /// AK-7: record an erased document's content hash, so the server removes its upload.
    pub fn put_erased_doc(&self, batch: &mut WriteBatch, sha: &str) {
        batch.put([P_ERASED_DOC, sha.as_bytes()].concat(), Vec::new());
    }

    /// AK-7: the content hashes of erased documents whose uploads are still to be removed.
    pub fn erased_doc_shas(&self) -> KResult<Vec<String>> {
        Ok(self
            .engine()
            .scan(P_ERASED_DOC)?
            .into_iter()
            .map(|(k, _)| String::from_utf8_lossy(&k[P_ERASED_DOC.len()..]).into_owned())
            .collect())
    }

    /// AK-7: the upload of an erased document is gone (or still used by a live one).
    pub fn clear_erased_doc(&self, sha: &str) -> KResult<()> {
        let mut batch = WriteBatch::new();
        batch.del([P_ERASED_DOC, sha.as_bytes()].concat());
        self.write_batch(&batch)
    }

    /// AK-7: drop the text of an event's note (its hash stays in the chain).
    pub fn delete_note(&self, batch: &mut WriteBatch, seq: u64) {
        batch.del(kn_key(seq));
    }

    /// A stored event with its note's text read back from `kn/` ("[erased]" once an erase deleted it).
    fn event_with_note(&self, bytes: &[u8]) -> KResult<KnowledgeEvent> {
        let mut ke = codec::decode_ke(bytes)?;
        if ke.note_hash.is_some() {
            ke.note = Some(match self.engine().get(&kn_key(ke.seq))? {
                Some(t) => String::from_utf8_lossy(&t).into_owned(),
                None => "[erased]".into(),
            });
        }
        Ok(ke)
    }

    pub fn get_event(&self, seq: u64) -> KResult<Option<KnowledgeEvent>> {
        match self.engine().get(&ke_key(seq))? {
            Some(b) => Ok(Some(self.event_with_note(&b)?)),
            None => Ok(None),
        }
    }

    /// Compare restore ancestry without exposing the stored event bytes.
    pub(crate) fn event_wire_matches(&self, seq: u64, expected: &[u8]) -> KResult<bool> {
        Ok(self.engine().get(&ke_key(seq))?.as_deref() == Some(expected))
    }

    pub fn scan_events(&self) -> KResult<Vec<KnowledgeEvent>> {
        let mut out = Vec::new();
        for (_, v) in self.engine().scan(P_KE)? {
            out.push(self.event_with_note(&v)?);
        }
        Ok(out)
    }

    /// P4-M4 — event replay seeking (TDD-EVENT-001): `scan_from` lands at
    /// the first seq past `after_seq` — no whole-journal scan, bounded by
    /// the engine's seek. Identical answers to the old filter (ker004).
    pub fn scan_events_after(&self, after_seq: u64) -> KResult<Vec<KnowledgeEvent>> {
        if after_seq == u64::MAX {
            return Ok(Vec::new()); // seq > u64::MAX is empty — the old filter's edge
        }
        let start = ke_key(after_seq + 1);
        let mut out = Vec::new();
        for (_, v) in self.engine().scan_from(P_KE, &start)? {
            out.push(self.event_with_note(&v)?);
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Idempotency
    // -----------------------------------------------------------------------

    pub fn put_idem(
        &self,
        batch: &mut WriteBatch,
        key: &str,
        koid: &KOID,
        version: u64,
        commit_ts: u64,
        kind: u8,
        request: Option<&[u8; 32]>,
        tail: Option<u64>,
    ) {
        batch.put(
            idem_key(key),
            encode_idem(koid, version, commit_ts, kind, request, tail),
        );
    }

    /// AK-7: delete every idempotency row that resolves to `koid` (a legal erase must not leave the caller's key pointing at it). The rows are keyed by the caller's key, so this
    /// scans the idempotency rows. No marker is left: natural keys (`deploy-program-{name}`, `ingest-file:{path}`) must write again after an erase.
    /// One erase scans every idempotency row; a batch (`Kernel::erase_many`, the scheduler's compaction) scans once.
    pub fn idem_rows_by_koid(&self) -> KResult<std::collections::HashMap<KOID, Vec<Vec<u8>>>> {
        let mut out: std::collections::HashMap<KOID, Vec<Vec<u8>>> = Default::default();
        for (k, v) in self.engine().scan(P_IDEM)? {
            out.entry(Dec::new(&v).koid()?).or_default().push(k);
        }
        Ok(out)
    }

    pub fn delete_idem_for(&self, batch: &mut WriteBatch, koid: &KOID) -> KResult<usize> {
        let mut n = 0;
        for (k, v) in self.engine().scan(P_IDEM)? {
            if Dec::new(&v).koid()? == *koid {
                batch.del(k);
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn get_idem(&self, key: &str) -> KResult<Option<(KOID, u64, u64)>> {
        Ok(self.get_idem_tagged(key)?.map(|(k, v, ts, _)| (k, v, ts)))
    }

    /// T-70 (POC-4): the idem row with its op-kind tag. Legacy rows written
    /// before the tag existed decode as kind None — replay as they always
    /// did (the cross-kind collision cannot be proven for them).
    pub fn get_idem_tagged(&self, key: &str) -> KResult<Option<(KOID, u64, u64, Option<u8>)>> {
        Ok(self
            .get_idem_request(key)?
            .map(|(k, v, ts, kind, _, _)| (k, v, ts, kind)))
    }

    /// The idem row with its op-kind tag and the fingerprint of the request that wrote it (None
    /// for a row written without one).
    #[allow(clippy::type_complexity)]
    pub fn get_idem_request(
        &self,
        key: &str,
    ) -> KResult<Option<(KOID, u64, u64, Option<u8>, Option<[u8; 32]>, Option<u64>)>> {
        match self.engine().get(&idem_key(key))? {
            Some(b) => {
                let mut d = Dec::new(&b);
                let k = d.koid()?;
                let v = d.u64()?;
                let ts = d.u64()?;
                let kind = if d.remaining() >= 1 {
                    Some(d.u8()?)
                } else {
                    None
                };
                let request = if d.remaining() >= 32 {
                    Some(d.hash256()?)
                } else {
                    None
                };
                let tail = if d.remaining() >= 8 {
                    Some(d.u64()?)
                } else {
                    None
                };
                Ok(Some((k, v, ts, kind, request, tail)))
            }
            None => Ok(None),
        }
    }

    // -----------------------------------------------------------------------
    // Tombstones
    // -----------------------------------------------------------------------

    pub fn put_tombstone(
        &self,
        batch: &mut WriteBatch,
        koid: &KOID,
        payload_hash: [u8; 32],
        seq: u64,
    ) {
        batch.put(tomb_key(koid), encode_tomb(payload_hash, seq));
        batch.put(K_ERASE_SEQ.to_vec(), seq.to_be_bytes().to_vec());
    }

    /// AK-7: every legally erased koid with its erase's journal seq (the archive's erasure ledger is built from these).
    pub fn erasures(&self) -> KResult<Vec<(KOID, u64)>> {
        let mut out = Vec::new();
        for (k, v) in self.engine().scan(P_TOMB)? {
            let id: [u8; KOID_LEN] = k[P_TOMB.len()..]
                .try_into()
                .map_err(|_| KError::Codec("tomb/ key is not one koid".into()))?;
            out.push((KOID::from_bytes(id), decode_tomb(&v)?.1));
        }
        Ok(out)
    }

    /// AK-7: the journal seq of the newest legal erase (0 = none); a purge is due while the bytes of erases up to it may remain.
    pub fn last_erase_seq(&self) -> KResult<u64> {
        Ok(match self.engine().get(K_ERASE_SEQ)? {
            Some(b) => u64::from_be_bytes(
                b.as_slice()
                    .try_into()
                    .map_err(|_| KError::Codec("meta/erase_seq is not 8 bytes".into()))?,
            ),
            None => 0,
        })
    }

    pub fn get_tombstone(&self, koid: &KOID) -> KResult<Option<([u8; 32], u64)>> {
        match self.engine().get(&tomb_key(koid))? {
            Some(b) => Ok(Some(decode_tomb(&b)?)),
            None => Ok(None),
        }
    }

    // -----------------------------------------------------------------------
    // Subscriptions
    // -----------------------------------------------------------------------

    pub fn put_subscription(&self, batch: &mut WriteBatch, id: &str, rec: &SubscriptionRecord) {
        batch.put(sub_key(id), encode_sub(rec));
    }

    pub fn delete_subscription(&self, batch: &mut WriteBatch, id: &str) {
        batch.del(sub_key(id));
    }

    pub fn scan_subscriptions(&self) -> KResult<Vec<(String, SubscriptionRecord)>> {
        let mut out = Vec::new();
        for (k, v) in self.engine().scan(P_SUB)? {
            if k.len() <= P_SUB.len() {
                continue;
            }
            let id = String::from_utf8(k[P_SUB.len()..].to_vec())
                .map_err(|_| KError::Codec("invalid subscription id bytes".into()))?;
            out.push((id, decode_sub(&v)?));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod review_decision_index_tests {
    use super::*;
    use crate::storage::store::MemoryEngine;

    #[test]
    fn newest_decision_uses_decided_at_then_koid_not_koid_alone() {
        let repo = KnowledgeRepository::new(Arc::new(MemoryEngine::new()));
        let target = KOID([0x11; KOID_LEN]);
        let earlier_high_id = KOID([0xee; KOID_LEN]);
        let later_low_id = KOID([0x01; KOID_LEN]);
        let mut batch = WriteBatch::new();
        repo.write_review_decision_index(&mut batch, &target, 100, &earlier_high_id);
        repo.write_review_decision_index(&mut batch, &target, 200, &later_low_id);
        repo.put_review_decision_index_marker(&mut batch);
        repo.write_batch(&batch).unwrap();
        assert_eq!(
            repo.latest_review_decision(&target).unwrap(),
            Some(later_low_id)
        );
        let same_time_high_id = KOID([0xff; KOID_LEN]);
        let mut tie = WriteBatch::new();
        repo.write_review_decision_index(&mut tie, &target, 200, &same_time_high_id);
        repo.write_batch(&tie).unwrap();
        assert_eq!(
            repo.latest_review_decision(&target).unwrap(),
            Some(same_time_high_id)
        );
    }
}
