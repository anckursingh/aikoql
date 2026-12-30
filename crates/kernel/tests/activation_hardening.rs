//! P0·3E activation hardening integration tests.
//!
//! Covers the three runtime verification gaps deferred from PR #123:
//! 1. Multi-threaded concurrent appends, deduplicated replays, conflicting
//!    replays, and hard erases on a live `IndexPhase::Active` projection.
//! 2. Protected-mode equivalence (ACL write deny + property read masking)
//!    between canonical mode and `Active` indexed mode — both when the policy
//!    predates promotion and when a new policy is added after promotion.
//! 3. 1,000-record structural metric comparison (20 x 50-record batches):
//!    canonical scans vs. `Active` zero-scan indexed probes.

use aikoql_kernel::knowledge::kom::{Metadata, Value};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::transaction::kernel::{
    IndexPhase, MemoryRecordClass, MemoryScopeKeyConfig, MEMORY_EVIDENCE_TYPE,
};
use aikoql_kernel::{
    Evidence, EvidenceMethod, ForgetMode, Kernel, ManualClock, MemoryEvidenceQuery,
    MemoryEvidenceRecord, MemoryVector, RememberRequest, Subject,
};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Barrier};

const KEY_V1: [u8; 32] = *b"hardening-domain-key-v1-01234567";

fn alice() -> Subject {
    let mut s = Subject::new("alice");
    s.roles = vec!["agent".into()];
    s.tenant = Some("tenant-a".into());
    s
}

fn ev_record(source: &str, event_id: &str, content: &str, ts_ms: u64) -> MemoryEvidenceRecord {
    MemoryEvidenceRecord {
        source_id: source.into(),
        event_id: Some(event_id.into()),
        content: content.into(),
        modality: "text".into(),
        observed_at_ms: Some(ts_ms),
        evidence: vec![Evidence::new(source, EvidenceMethod::HumanProvided)],
        ..Default::default()
    }
}

fn event_identity_key(source: &str, event_id: &str) -> String {
    let payload = serde_json::json!([1, source, event_id]).to_string();
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

fn install_deny_policy(k: &Kernel, principal: &str, action: &str, hidden_prop: Option<&str>) {
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (name, value) in [
        ("name", "activation-hardening-policy"),
        ("effect", "deny"),
        ("principal", principal),
        ("action", action),
        ("resource_type", MEMORY_EVIDENCE_TYPE),
    ] {
        req.properties
            .insert(name.into(), Value::Text(value.into()));
    }
    if let Some(prop) = hidden_prop {
        req.properties.insert(
            "properties".into(),
            Value::List(vec![Value::Text(prop.into())]),
        );
    }
    k.remember(req).unwrap();
}

fn open_active_kernel() -> (Kernel, Subject) {
    let k = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(100_000)),
        17,
    )
    .unwrap()
    .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
    let a = alice();
    (k, a)
}

use aikoql_kernel::knowledge::kom::KError;

fn promote_active(k: &Kernel, owner: &Subject) -> u64 {
    k.build_memory_identity_shadow(owner, 1, &KEY_V1).unwrap();
    let ver = k.verify_memory_identity_shadow(owner, 1, &KEY_V1).unwrap();
    assert!(
        ver.is_clean(),
        "expected clean shadow before promotion: {ver:?}"
    );
    let active = k
        .promote_memory_identity_index(owner, ver.generation, ver.revision, IndexPhase::Active)
        .unwrap();
    assert_eq!(active.phase, IndexPhase::Active);
    active.generation
}

#[test]
fn active_concurrent_appends_replays_and_erases_preserve_parity() {
    let (k, a) = open_active_kernel();

    // Seed 4 victim events and promote to Active before starting concurrent workers.
    let victims: Vec<_> = (0..4)
        .map(|i| {
            ev_record(
                "src-victim",
                &format!("v-{i}"),
                &format!("victim payload {i}"),
                10 + i,
            )
        })
        .collect();
    k.append_memory_evidence(a.clone(), "seed-victims", victims)
        .unwrap();
    let promoted = promote_active(&k, &a);

    let victim_koids: Vec<_> = (0..4)
        .map(|i| {
            let key = event_identity_key("src-victim", &format!("v-{i}"));
            k.lookup_memory_identity_with_fallback(
                &a,
                MemoryRecordClass::Evidence,
                &key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .expect("seeded victim must be indexed")
        })
        .collect();

    // Spawn 8 workers via clone_handle():
    // - 6 writers append 5 unique events + 1 shared overlapping event + 1 replay of v-0
    // - 2 erasers hard-erase v-1..=v-3
    let shared = ev_record("src-conc", "shared-ev", "shared concurrent fact", 500);
    let v0_replay = ev_record("src-victim", "v-0", "victim payload 0", 10);
    let barrier = Arc::new(Barrier::new(8));

    let mut writer_handles = Vec::new();
    for t in 0..6u64 {
        let kh = k.clone_handle();
        let owner = a.clone();
        let bar = Arc::clone(&barrier);
        let sh = shared.clone();
        let v0 = v0_replay.clone();
        writer_handles.push(std::thread::spawn(move || {
            bar.wait();
            let mut batch = Vec::with_capacity(7);
            batch.push(v0);
            batch.push(sh);
            for j in 0..5u64 {
                batch.push(ev_record(
                    "src-conc",
                    &format!("w-{t}-{j}"),
                    &format!("worker {t} item {j}"),
                    1000 + t * 10 + j,
                ));
            }
            kh.append_memory_evidence(owner, &format!("wb-{t}"), batch)
        }));
    }

    let mut eraser_handles = Vec::new();
    for (idx, koids) in [
        vec![victim_koids[1], victim_koids[2]],
        vec![victim_koids[3]],
    ]
    .into_iter()
    .enumerate()
    {
        let kh = k.clone_handle();
        let owner = a.clone();
        let bar = Arc::clone(&barrier);
        eraser_handles.push(std::thread::spawn(move || {
            bar.wait();
            for koid in koids {
                kh.forget(&owner, &koid, ForgetMode::Erase, None, None)
                    .unwrap();
            }
            idx
        }));
    }

    let mut inserted = 0usize;
    let mut deduped = 0usize;
    for h in writer_handles {
        let res = h
            .join()
            .unwrap()
            .expect("concurrent active append must succeed");
        inserted += res.inserted;
        deduped += res.deduplicated;
    }
    for h in eraser_handles {
        h.join().unwrap();
    }

    // 6 writers * 5 unique = 30 unique + 1 shared = 31 inserted;
    // 5 deduped shared + 6 deduped v-0 replays = 11 deduped.
    assert_eq!(inserted, 31);
    assert_eq!(deduped, 11);

    // Conflicting replay of the shared event must still fail loudly with the exact conflict error (R2-03).
    let tampered = ev_record("src-conc", "shared-ev", "TAMPERED content", 500);
    let err = k
        .append_memory_evidence(a.clone(), "conflict-batch", vec![tampered])
        .unwrap_err();
    assert!(
        matches!(
            &err,
            KError::InvalidObject(s) if s == "event identity already used with different content"
        ),
        "expected exact conflict error, got: {err:?}"
    );

    // None of the erased victims may be served (must return NotFound).
    for (i, koid) in victim_koids.iter().enumerate().skip(1) {
        let err = k.get(a.clone(), koid).unwrap_err();
        assert!(
            matches!(err, KError::NotFound(_)),
            "erased victim v-{i} must return NotFound, got: {err:?}"
        );
    }

    // Verify the ORIGINAL promoted generation directly WITHOUT rebuilding first (R1-01):
    // 1 surviving victim (v-0) + 31 inserted = 32 live evidence records.
    let live = k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap();
    assert_eq!(live.generation, promoted);
    assert_eq!(live.phase, IndexPhase::Active);
    assert_eq!(live.verified_at_head, k.journal_head().unwrap().0);
    let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
    assert!(
        ver.is_clean(),
        "post-concurrency live parity failed: {ver:?}"
    );
    assert_eq!(ver.evidence.canonical_count, 32);
    assert_eq!(ver.evidence.indexed_count, 32);
}

#[test]
fn active_protected_mode_acl_and_masking_match_canonical() {
    fn run_scenario(active: bool) -> (usize, usize, bool, bool, bool) {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(100_000)),
            23,
        )
        .unwrap();
        let k = if active {
            k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
        } else {
            k
        };
        let a = alice();

        let mut secret = ev_record("s", "first", "blue bicycle", 100);
        secret.entities = vec!["confidential-entity".into()];
        secret.vector = Some(MemoryVector {
            model: "model".into(),
            values: vec![1., 0.],
        });
        k.append_memory_evidence(a.clone(), "seed", vec![secret.clone()])
            .unwrap();

        let seed_head = k.journal_head().unwrap().0;

        install_deny_policy(&k, "alice", "read", Some("entities"));
        install_deny_policy(&k, "bob", "write", None);

        if active {
            promote_active(&k, &a);
        }

        // 1. Read masking must hide `entities` and suppress semantic & secret-entity queries.
        let hits = k
            .search_memory_evidence(
                a.clone(),
                &MemoryEvidenceQuery {
                    text: "blue bicycle".into(),
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        let entities_hidden = !hits[0].passages[0].properties.contains_key("entities");
        let semantic_hidden = hits[0].passages[0].semantic.is_none();
        let secret_empty = k
            .search_memory_evidence(
                a.clone(),
                &MemoryEvidenceQuery {
                    text: "confidential entity".into(),
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap()
            .is_empty();

        // 2. Append with masked property must fail with PropertyDenied without advancing journal head.
        secret.event_id = Some("second".into());
        let h1 = k.journal_head().unwrap();
        let err = k
            .append_memory_evidence(a.clone(), "denied-alice", vec![secret.clone()])
            .unwrap_err();
        assert!(
            matches!(err, KError::PropertyDenied { .. }),
            "expected PropertyDenied for masked-property append, got: {err:?}"
        );
        assert_eq!(k.journal_head().unwrap(), h1);

        // 3. Freshly promoted Bob type-level write deny must fail with AccessDenied without
        //    advancing journal head or running canonical scans (R1-02, R1-04).
        let mut bob = Subject::new("bob");
        bob.roles = vec!["agent".into()];
        bob.tenant = Some("tenant-a".into());
        if active {
            promote_active(&k, &bob);
            let live_bob = k.memory_identity_shadow_meta(&bob, 1, &KEY_V1).unwrap();
            assert_eq!(live_bob.phase, IndexPhase::Active);
            // Bob has no owner-local writes and inherits the pre-binding seed watermark.
            assert_eq!(live_bob.verified_at_head, seed_head);
            assert!(k.journal_head().unwrap().0 > seed_head);
        }
        let h2 = k.journal_head().unwrap();
        let before_bob = k.memory_identity_metrics();
        let err = k
            .append_memory_evidence(bob, "denied-bob", vec![secret])
            .unwrap_err();
        let after_bob = k.memory_identity_metrics();
        assert!(
            matches!(err, KError::AccessDenied { .. }),
            "expected AccessDenied for Bob write deny, got: {err:?}"
        );
        assert_eq!(k.journal_head().unwrap(), h2);
        if active {
            assert!(
                after_bob.indexed_probes > before_bob.indexed_probes,
                "freshly promoted Bob must execute indexed probes on write attempt"
            );
            assert_eq!(after_bob.canonical_scans, before_bob.canonical_scans);
        }

        if active {
            assert!(k
                .verify_memory_identity_shadow(&a, 1, &KEY_V1)
                .unwrap()
                .is_clean());
        }

        let visible_count = k
            .search_memory_evidence(
                a.clone(),
                &MemoryEvidenceQuery {
                    text: "blue bicycle".into(),
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap()
            .len();

        (
            hits.len(),
            visible_count,
            entities_hidden,
            semantic_hidden,
            secret_empty,
        )
    }

    let canonical = run_scenario(false);
    let active = run_scenario(true);
    assert_eq!(active, canonical);
    assert_eq!(active, (1, 1, true, true, true));

    // A policy added after promotion must still deny the write on the indexed path.
    let (k, a) = open_active_kernel();
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();
    promote_active(&k, &a);
    install_deny_policy(&k, "alice", "write", None);
    let h = k.journal_head().unwrap();
    let before_deny = k.memory_identity_metrics();
    let err = k
        .append_memory_evidence(
            a.clone(),
            "after-deny",
            vec![ev_record("s", "e2", "blocked", 2)],
        )
        .unwrap_err();
    assert!(
        matches!(err, KError::AccessDenied { .. }),
        "expected AccessDenied after post-promotion deny policy, got: {err:?}"
    );
    assert_eq!(k.journal_head().unwrap(), h);
    let after_deny = k.memory_identity_metrics();
    assert!(after_deny.indexed_probes > before_deny.indexed_probes);
    assert_eq!(after_deny.canonical_scans, before_deny.canonical_scans);
}

#[test]
fn active_1k_append_avoids_canonical_scans_vs_canonical_baseline() {
    const BATCHES: usize = 20;
    const BATCH_SIZE: usize = 50;

    fn run_1k(active: bool) -> (u64, u64) {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(100_000)),
            31,
        )
        .unwrap();
        let k = if active {
            k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
        } else {
            k
        };
        let a = alice();

        k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "seed-0", "init", 1)])
            .unwrap();
        if active {
            promote_active(&k, &a);
        }

        let before = k.memory_identity_metrics();
        let start = std::time::Instant::now();
        for b in 0..BATCHES {
            let batch: Vec<_> = (0..BATCH_SIZE)
                .map(|i| {
                    let id = b * BATCH_SIZE + i;
                    ev_record(
                        "s1k",
                        &format!("ev-{id}"),
                        &format!("record {id}"),
                        10 + id as u64,
                    )
                })
                .collect();
            let res = k
                .append_memory_evidence(a.clone(), &format!("batch-{b}"), batch)
                .unwrap();
            assert_eq!(res.inserted, BATCH_SIZE);
        }
        let elapsed = start.elapsed();
        let after = k.memory_identity_metrics();
        let scans = after.canonical_scans - before.canonical_scans;
        let probes = after.indexed_probes - before.indexed_probes;
        eprintln!(
            "1k append ({}): canonical_scans={scans}, indexed_probes={probes}, elapsed={elapsed:?}",
            if active { "active" } else { "canonical" }
        );
        if active {
            let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            assert!(ver.is_clean(), "1k active parity failed: {ver:?}");
            assert_eq!(
                ver.evidence.canonical_count,
                (1 + BATCHES * BATCH_SIZE) as u64
            );
        }
        (scans, probes)
    }

    let (canon_scans, canon_probes) = run_1k(false);
    let (active_scans, active_probes) = run_1k(true);

    assert!(canon_scans > 0, "canonical baseline must perform scans");
    assert_eq!(
        canon_probes, 0,
        "canonical baseline must not use indexed probes"
    );
    assert_eq!(
        active_scans, 0,
        "Active 1k append must perform zero canonical scans"
    );
    assert_eq!(
        active_probes,
        (BATCHES * (BATCH_SIZE + 1)) as u64,
        "Active 1k append must probe exactly 1 batch receipt + BATCH_SIZE events per batch (R1-05)"
    );
}

// ---------------------------------------------------------------------------
// R2-01 / R2-02: Deterministic AuthManager::load torn-read & retry regression tests
// ---------------------------------------------------------------------------

use aikoql_kernel::knowledge::kom::KResult;
use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

type ScanHook = Arc<dyn Fn(usize, &MemoryEngine) -> Result<(), KError> + Send + Sync>;

/// Deterministic `StorageEngine` wrapper that fires a hook on `scan(b"head/")`
/// (the exact enumeration step inside `AuthManager::load`).
struct HeadScanHookEngine {
    inner: Arc<MemoryEngine>,
    head_scans: AtomicUsize,
    in_hook: AtomicBool,
    on_head_scan: Mutex<Option<ScanHook>>,
}

impl HeadScanHookEngine {
    fn new(inner: Arc<MemoryEngine>) -> Self {
        Self {
            inner,
            head_scans: AtomicUsize::new(0),
            in_hook: AtomicBool::new(false),
            on_head_scan: Mutex::new(None),
        }
    }

    fn set_hook(
        &self,
        hook: impl Fn(usize, &MemoryEngine) -> Result<(), KError> + Send + Sync + 'static,
    ) {
        *self.on_head_scan.lock().unwrap() = Some(Arc::new(hook));
    }

    fn clear_hook(&self) {
        *self.on_head_scan.lock().unwrap() = None;
    }

    fn reset_count(&self) {
        self.head_scans.store(0, Ordering::SeqCst);
    }

    fn count(&self) -> usize {
        self.head_scans.load(Ordering::SeqCst)
    }
}

impl StorageEngine for HeadScanHookEngine {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix == b"head/" {
            let res = self.inner.scan(prefix)?;
            let hook = self.on_head_scan.lock().unwrap().clone();
            if let Some(hook) = hook {
                if !self.in_hook.swap(true, Ordering::SeqCst) {
                    let n = self.head_scans.fetch_add(1, Ordering::SeqCst) + 1;
                    let r = hook(n, &self.inner);
                    self.in_hook.store(false, Ordering::SeqCst);
                    r?;
                }
            }
            return Ok(res);
        }
        self.inner.scan(prefix)
    }

    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        self.inner.write_batch(batch)
    }

    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_from(prefix, start)
    }

    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_page(prefix, after, limit)
    }
}

fn open_hooked_kernel(active: bool) -> (Kernel, Arc<HeadScanHookEngine>, Subject) {
    let inner = Arc::new(MemoryEngine::new());
    let hooked = Arc::new(HeadScanHookEngine::new(inner));
    let k = Kernel::open(hooked.clone(), Arc::new(ManualClock::new(100_000)), 41).unwrap();
    let k = if active {
        k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
    } else {
        k
    };
    (k, hooked, alice())
}

#[test]
fn auth_load_enforces_current_policy_without_scanning_all_heads() {
    for active in [false, true] {
        let (k, hooked, a) = open_hooked_kernel(active);
        k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
            .unwrap();
        if active {
            promote_active(&k, &a);
        }
        install_deny_policy(&k, "alice", "write", None);
        let head = k.journal_head().unwrap();
        hooked.set_hook(|_, _| {
            Err(KError::Store("authorization scanned all heads".into()))
        });

        let err = k
            .append_memory_evidence(a, "denied", vec![ev_record("s", "e2", "blocked", 2)])
            .unwrap_err();
        assert!(matches!(err, KError::AccessDenied { .. }), "got {err:?}");
        assert_eq!(k.journal_head().unwrap(), head);
        assert_eq!(hooked.count(), 0);
    }
}

#[test]
fn r2_01_concurrent_erase_during_auth_load_retries_and_matches_modes() {
    for active in [false, true] {
        let (k, hooked, a) = open_hooked_kernel(active);
        k.append_memory_evidence(
            a.clone(),
            "seed",
            vec![
                ev_record("s", "keep", "keep me", 10),
                ev_record("s", "erase-me", "erase me", 20),
            ],
        )
        .unwrap();
        let victim_key = event_identity_key("s", "erase-me");
        let victim = k
            .lookup_memory_identity_with_fallback(
                &a,
                MemoryRecordClass::Evidence,
                &victim_key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .expect("seeded victim must exist");
        if active {
            promote_active(&k, &a);
        }

        // Perform a REAL ForgetMode::Erase inside scan(b"head/") and return Ok(()) so
        // AuthManager::load receives the pre-erase head list and naturally emits
        // MISSING_HEAD_VERSION when get_object_version(&victim, ts) returns Ok(None).
        let k_bg = k.clone_handle();
        let a_bg = a.clone();
        hooked.reset_count();
        hooked.set_hook(move |n, _engine| {
            if n == 1 {
                k_bg.forget(&a_bg, &victim, ForgetMode::Erase, None, None)?;
            }
            Ok(())
        });

        let res = k
            .append_memory_evidence(
                a.clone(),
                "after-torn-read",
                vec![
                    ev_record("s", "keep", "keep me", 10),
                    ev_record("s", "new-ev", "new payload", 30),
                ],
            )
            .expect("real concurrent erase during AuthManager::load must retry and succeed");
        hooked.clear_hook();
        assert_eq!(res.inserted, 1);
        assert_eq!(res.deduplicated, 1);
        assert!(
            matches!(k.get(a.clone(), &victim).unwrap_err(), KError::NotFound(_)),
            "erased victim must remain gone"
        );
        assert!(
            hooked.count() >= 2,
            "mode active={active} must have exercised retry path (head_scans={})",
            hooked.count()
        );
    }
}

#[test]
fn r2_01_same_batch_replay_during_concurrent_erase_is_idempotent() {
    for active in [false, true] {
        let (k, hooked, a) = open_hooked_kernel(active);
        let batch = vec![ev_record("s", "dup-1", "deterministic payload", 10)];
        let first = k
            .append_memory_evidence(a.clone(), "same-batch", batch.clone())
            .unwrap();
        assert_eq!(first.inserted, 1);

        // Seed a separate victim so erasing it leaves the replayed batch receipt intact.
        k.append_memory_evidence(
            a.clone(),
            "victim-batch",
            vec![ev_record("s", "replay-victim", "erase during replay", 20)],
        )
        .unwrap();
        let victim_key = event_identity_key("s", "replay-victim");
        let victim = k
            .lookup_memory_identity_with_fallback(
                &a,
                MemoryRecordClass::Evidence,
                &victim_key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .expect("seeded replay victim must exist");
        if active {
            promote_active(&k, &a);
        }

        // Fire the REAL ForgetMode::Erase on the THIRD head/ scan (inside the replay
        // result lookup: memory_batch_result / memory_batch_result_indexed, after
        // preparation scans #1 and #2 return None) so both replay-specific retry guards
        // are directly exercised.
        let k_bg = k.clone_handle();
        let a_bg = a.clone();
        hooked.reset_count();
        hooked.set_hook(move |n, _engine| {
            if n == 3 {
                k_bg.forget(&a_bg, &victim, ForgetMode::Erase, None, None)?;
            }
            Ok(())
        });

        let replay = k
            .append_memory_evidence(a.clone(), "same-batch", batch)
            .expect("same-batch replay during real concurrent erase must succeed idempotently");
        hooked.clear_hook();
        // Same-batch replay returns the immutable receipt from the first execution.
        assert_eq!(replay.inserted, first.inserted);
        assert_eq!(replay.deduplicated, first.deduplicated);
        assert!(
            matches!(k.get(a.clone(), &victim).unwrap_err(), KError::NotFound(_)),
            "erased replay victim must remain gone"
        );
        assert!(
            hooked.count() >= 4,
            "mode active={active} must retry after replay-path torn read (head_scans={})",
            hooked.count()
        );
    }
}

#[test]
fn r2_01_missing_version_unchanged_journal_and_unrelated_errors_fail_immediately() {
    // 1. Missing version with UNCHANGED journal head MUST fail immediately without retry.
    let (k, hooked, a) = open_hooked_kernel(true);
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();
    promote_active(&k, &a);

    hooked.reset_count();
    hooked.set_hook(|_n, _engine| Err(KError::Store("head points at missing version".into())));
    let err = k
        .append_memory_evidence(a.clone(), "b2", vec![ev_record("s", "e2", "fail", 2)])
        .unwrap_err();
    hooked.clear_hook();
    assert!(
        matches!(&err, KError::Store(s) if s == "head points at missing version"),
        "expected immediate MISSING_HEAD_VERSION error, got: {err:?}"
    );
    assert_eq!(hooked.count(), 1, "unchanged journal head must NOT retry");

    // 2. Unrelated storage error MUST fail immediately without retry.
    hooked.reset_count();
    hooked.set_hook(|_n, _engine| Err(KError::Store("unrelated disk io error".into())));
    let err = k
        .append_memory_evidence(a.clone(), "b3", vec![ev_record("s", "e3", "fail", 3)])
        .unwrap_err();
    hooked.clear_hook();
    assert!(
        matches!(&err, KError::Store(s) if s == "unrelated disk io error"),
        "expected immediate unrelated Store error, got: {err:?}"
    );
    assert_eq!(hooked.count(), 1, "unrelated storage error must NOT retry");
}

#[test]
fn r2_02_repeated_missing_version_exhausts_budget_and_preserves_original_error() {
    let (k, hooked, a) = open_hooked_kernel(false);
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();

    let k_bg = k.clone_handle();
    let a_bg = a.clone();
    hooked.reset_count();
    hooked.set_hook(move |n, _engine| {
        let mut req = RememberRequest::create(
            a_bg.clone(),
            Metadata {
                type_name: "aikoql:note".into(),
                tenant: a_bg.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("label".into(), Value::Text(format!("tick-{n}")));
        k_bg.remember(req)?;
        Err(KError::Store("head points at missing version".into()))
    });

    let err = k
        .append_memory_evidence(a.clone(), "exhaust", vec![ev_record("s", "e2", "nope", 2)])
        .unwrap_err();
    hooked.clear_hook();

    assert!(
        matches!(&err, KError::Store(s) if s == "head points at missing version"),
        "retry exhaustion MUST preserve original KError::Store, got: {err:?}"
    );
    assert_eq!(
        hooked.count(),
        8,
        "must exhaust exactly MAX_ATTEMPTS = 8 before returning original error"
    );
}
