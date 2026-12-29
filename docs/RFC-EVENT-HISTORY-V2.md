# RFC: Versioned Event-History Storage Envelope (V2)

**Status:** Draft (Phase 6a — Format RFC)  
**Date:** 2026-12-29  
**Anchor:** `main` @ `a0f5df9` (`AIKOQL_Seven_Optimizations_LLD.md` §3 / **P1 · 6**)

---

## 1. Problem Statement

On every update to a knowledge object (`crates/kernel/src/transaction/kernel.rs`), `event_refs` is cloned from the prior head and the new event reference is appended. `codec.rs` serializes the entire `event_refs` list into every version using 17 fixed bytes per reference (`seq: u64`, `kind: u8`, `commit_ts: u64`) plus the list length.

For a single hot object updated `V` times (one event per version), cumulative encoded reference bytes grow quadratically: `17 × V × (V + 1) / 2` bytes (~8.5 MB at `V = 1,000`; ~850 MB at `V = 10,000`; ~85 GB at `V = 100,000`), excluding compression, WAL, replication, and other fields.

## 2. Design Decision

Separate the **storage envelope (V2)** from the **canonical logical KnowledgeObject (V1)**:

- Preserve V1 canonical bytes for payload hashing, history signatures, idempotency fingerprints, and admission accounting.
- Keep legacy and V1 decoders intact (`decode_ko_wire`).
- Reserve a new, distinct **V2 discriminator** in the envelope registry. Unknown versions MUST fail closed — never silently interpreted as legacy.

### 2.1 V2 Envelope Layout (big-endian integers, canonical 16-byte KOID)

| Field | Encoding & Validation |
|---|---|
| `discriminator` | Reserved V2 byte tag (fail closed on unknown tag) |
| `body_len`, `body` | `u32` + bounded canonical V1 logical body with **empty** `event_refs` (all other fields unchanged) |
| `history_generation` | `u64` selecting immutable history namespace |
| `ref_count` | `u64` checked against per-object high watermark and allocation limits |
| `tail` | `seq: u64`, `kind: u8`, `commit_ts: u64` matching final reference |
| `integrity` | Existing storage integrity checks + exact reconstruction verification against historical payload hashes |

### 2.2 History Key Family (`eh/`)

```text
Key:   b"eh/" | fmt: u8 (1) | generation: u64 BE | koid: [u8; 16] | ordinal: u64 BE (1-based)
Value: seq: u64 BE | kind: u8 | commit_ts: u64 BE  (17 bytes immutable)
```

A per-object watermark records `(count: u64, last_seq: u64)`. Any version addresses prefix `1..=count`.

- **Missing ordinal, duplicate conflict, or mismatched tail** is a hard corruption error (`KError::Codec` / `KError::Store`), never a partial history.
- Exceptional histories (e.g., reset chains) stay in V1 until separately specified.
- All size arithmetic uses checked math before allocating.

## 3. Write & Read Paths

- **Write path:** Shared encoder for single-row and transaction commits. Finalize canonical logical KO first, compute payload hash / signature / idempotency / admission bytes from the exact same bytes as V1, validate prior watermark & prefix, then atomically write the new `eh/` ordinal, watermark, V2 envelope, and normal mutations in one `WriteBatch`.
- **Read modes:** `Full` (reconstructs list in bounded pages, validates count and tail), `Scoring` (explicitly accepts V2 or falls back to `Full`), and `EventAt(ordinal)` (direct point read for retry lookup).
- **Replication / Backup / PITR:** `eh/` rows are part of the canonical store namespace and MUST be replicated, backed up, and restored together with KO versions. Projected history MUST NOT depend on a live journal subject to retention pruning.
- **Erasure:** Hard-erasing a KO deletes every `eh/` row and watermark alongside its versions.

## 4. Phased Rollout & Rollback

1. **6a — Format RFC (this document):** Freeze golden bytes (legacy, V1, V2 across signed, encrypted, tombstoned, transaction, and retry fixtures). Approve reader floor, allocation limits, and external preflight preventing downlevel binaries from opening V2 stores.
2. **6b — Dual readers only:** Keep writing V1. Build `eh/` in shadow, verify prefix compatibility, compare reconstructed canonical bytes, payload hashes, traces, and replay outcomes. Never mutate historical V1 records.
3. **6c — Canary writes:** Fence all replicas, restore tools, and readers at the dual-reader release. Enable V2 for new versions of verified objects only.
4. **6d — Recovery drills:** Crash before/after batch boundary; restore mixed V1/V2 checkpoint + WAL replay; promote replica; corrupt one `eh/` entry in a disposable fixture and verify deterministic failure; verify erasure removes all `eh/` rows.
5. **Rollback (never downgrade in place):** Stop new V2 writes on dual-reader binaries, produce an isolated V1 copy under a write freeze using a storage-level converter, rebuild derived indexes, verify all versions/counts/journal/retries/erasures/signatures, then reopen on the prior release only after validation.

## 5. Acceptance Gate

Compare 10,000 updates on one KO vs. 1 update on 10,000 KOs. Report logical history bytes, compressed segment bytes, signing CPU, full-read latency, and recovery duration separately. Incremental `eh/` storage MUST grow linearly (`O(V)`) for a verified chain.
