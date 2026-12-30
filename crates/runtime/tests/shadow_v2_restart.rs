//! Real on-disk Storage V2 durable restart integration test for P0·3C
//! (`crates/kernel/src/transaction/kernel/memory_evidence/shadow.rs`).
//!
//! Lives in `aikoql-runtime` because `aikoql-kernel` does not depend on
//! `aikoql-storage-v2` (acyclic DAG). Exercises real `AikoqlStorageEngineV2`
//! drop + reopen from disk across:
//! - shadow build (`verified_at_head == 0`) -> independent parity verify (`verified_at_head > 0`),
//! - durable persistence of `mm/`, `mg/`, `me/`, `mb/`, `mr/`, `mc/` across restart,
//! - fast-path forward lookup (`used_index == true`) after disk reopen,
//! - key-rotation rebuild (`key_version = 1` -> `2`) with global monotonic `mg/` generation
//!   and collision-free parity verification across another full disk reopen,
//! - `IndexPhase::Dirty` persistence and canonical fallback across disk reopen.

use aikoql_kernel::transaction::kernel::{IndexPhase, MemoryRecordClass};
use aikoql_kernel::{Evidence, EvidenceMethod, Kernel, ManualClock, MemoryEvidenceRecord, Subject};
use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::AikoqlStorageEngineV2;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const KEY_V1: &[u8] = b"v2-restart-domain-key-v1-0123456";
const KEY_V2: &[u8] = b"v2-restart-domain-key-v2-9876543";

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aikoql-shadow-v2-restart-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_v2_kernel(path: &Path) -> Kernel {
    let cfg = Config::new(path.to_path_buf());
    let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
    Kernel::open(engine, Arc::new(ManualClock::new(10_000)), 42).unwrap()
}

fn subject(tenant: &str, name: &str) -> Subject {
    let mut s = Subject::new(name);
    s.roles = vec!["agent".into()];
    s.tenant = Some(tenant.into());
    s
}

fn record(source: &str, event_id: &str, content: &str) -> MemoryEvidenceRecord {
    MemoryEvidenceRecord {
        source_id: source.into(),
        event_id: Some(event_id.into()),
        content: content.into(),
        modality: "text".into(),
        observed_at_ms: Some(1000),
        evidence: vec![Evidence::new(source, EvidenceMethod::HumanProvided)],
        ..Default::default()
    }
}

fn event_identity_key(source_id: &str, event_id: &str) -> String {
    let payload = serde_json::json!([1, source_id, event_id]).to_string();
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

#[test]
fn shadow_index_survives_storage_v2_durable_restart_rotation_and_dirty_fallback() {
    let dir = TempDb::new("lifecycle");
    let alice = subject("tenant-a", "alice");
    let ev_key = event_identity_key("src-1", "evt-1");

    // 1. Open real on-disk Storage V2, append data, build unverified shadow, verify independently.
    let (meta_v1, verified_rev, verified_head, target_koid) = {
        let k = open_v2_kernel(dir.path());
        let res = k
            .append_memory_evidence(
                alice.clone(),
                "batch-v2-1",
                vec![
                    record("src-1", "evt-1", "durable alpha"),
                    record("src-1", "evt-2", "durable beta"),
                ],
            )
            .unwrap();
        assert_eq!(res.inserted, 2);

        let (built, lock_us) = k
            .build_memory_identity_shadow_timed(&alice, 1, KEY_V1)
            .unwrap();
        assert_eq!(built.phase, IndexPhase::Shadow);
        assert_eq!(built.verified_at_head, 0);
        assert!(lock_us < 10_000_000);

        let parity = k.verify_memory_identity_shadow(&alice, 1, KEY_V1).unwrap();
        assert!(parity.is_clean(), "initial v2 parity failed: {parity:?}");
        assert!(parity.revision > built.revision);

        let post = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                1,
                KEY_V1,
            )
            .unwrap();
        assert!(post.used_index && !post.fell_back);
        let koid = post.koid.unwrap();
        let meta = k.memory_identity_shadow_meta(&alice, 1, KEY_V1).unwrap();
        assert!(meta.verified_at_head > 0);
        (built, meta.revision, meta.verified_at_head, koid)
    }; // Kernel + AikoqlStorageEngineV2 dropped completely.

    // 2. Reopen from disk and assert metadata, parity, and fast-path lookup survive restart.
    let meta_v2 = {
        let k = open_v2_kernel(dir.path());
        let meta = k.memory_identity_shadow_meta(&alice, 1, KEY_V1).unwrap();
        assert_eq!(meta.generation, meta_v1.generation);
        assert_eq!(meta.revision, verified_rev);
        assert_eq!(meta.verified_at_head, verified_head);
        assert_eq!(meta.phase, IndexPhase::Shadow);

        let lookup = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                1,
                KEY_V1,
            )
            .unwrap();
        assert_eq!(lookup.koid, Some(target_koid));
        assert!(lookup.used_index && !lookup.fell_back);

        // 3. Key rotation rebuild allocates a strictly newer global generation.
        let built_v2 = k.build_memory_identity_shadow(&alice, 2, KEY_V2).unwrap();
        assert!(built_v2.generation > meta_v1.generation);
        let p_v2 = k.verify_memory_identity_shadow(&alice, 2, KEY_V2).unwrap();
        assert!(p_v2.is_clean(), "v2 rotated parity failed: {p_v2:?}");
        built_v2
    }; // Drop again.

    // 4. Reopen from disk and verify BOTH key_version=1 and key_version=2 remain isolated & clean.
    {
        let k = open_v2_kernel(dir.path());
        let p1 = k.verify_memory_identity_shadow(&alice, 1, KEY_V1).unwrap();
        let p2 = k.verify_memory_identity_shadow(&alice, 2, KEY_V2).unwrap();
        assert!(p1.is_clean(), "v1 after second reopen: {p1:?}");
        assert!(p2.is_clean(), "v2 after second reopen: {p2:?}");
        assert_eq!(p1.generation, meta_v1.generation);
        assert_eq!(p2.generation, meta_v2.generation);

        // Mark v1 Dirty and verify it persists across restart.
        let dirty = k
            .mark_memory_identity_dirty(&alice, 1, KEY_V1, "simulated restart fault")
            .unwrap();
        assert_eq!(dirty.phase, IndexPhase::Dirty);
    }

    // 5. Final reopen: v1 falls back cleanly to canonical; v2 remains healthy & indexed.
    {
        let k = open_v2_kernel(dir.path());
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, 1, KEY_V1)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
        let r1 = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                1,
                KEY_V1,
            )
            .unwrap();
        assert_eq!(r1.koid, Some(target_koid));
        assert!(!r1.used_index && r1.fell_back);

        let r2 = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                2,
                KEY_V2,
            )
            .unwrap();
        assert_eq!(r2.koid, Some(target_koid));
        assert!(r2.used_index && !r2.fell_back);
    }
}
