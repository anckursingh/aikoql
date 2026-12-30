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

use aikoql_kernel::knowledge::kom::{LifecycleState, Metadata, Origin, Value};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::transaction::kernel::{
    IndexPhase, MemoryRecordClass, MemoryScopeKeyConfig, Remembered, TransactionOp,
    MEMORY_EVIDENCE_TYPE,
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

fn deny_policy_request(
    principal: &str,
    action: &str,
    hidden_prop: Option<&str>,
) -> RememberRequest {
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
    req
}

fn install_deny_policy(
    k: &Kernel,
    principal: &str,
    action: &str,
    hidden_prop: Option<&str>,
) -> Remembered {
    k.remember(deny_policy_request(principal, action, hidden_prop))
        .unwrap()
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
// Deterministic authorization snapshot regressions
// ---------------------------------------------------------------------------

use aikoql_kernel::knowledge::kom::KResult;
use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

type ScanHook = Arc<dyn Fn(usize, &MemoryEngine) -> Result<(), KError> + Send + Sync>;
type AckHook = Box<dyn FnOnce(&MemoryEngine) -> KResult<()> + Send>;

/// Run a hook just after capturing a selected prefix scan.
struct HeadScanHookEngine {
    inner: Arc<MemoryEngine>,
    head_scans: AtomicUsize,
    in_hook: AtomicBool,
    fail_write: AtomicBool,
    fail_ack: AtomicBool,
    fail_ack_probe: AtomicBool,
    fail_journal_read: AtomicBool,
    after_failed_ack: Mutex<Option<AckHook>>,
    before_evidence_probe: Mutex<Option<AckHook>>,
    on_head_scan: Mutex<Option<(&'static [u8], ScanHook)>>,
}

impl HeadScanHookEngine {
    fn new(inner: Arc<MemoryEngine>) -> Self {
        Self {
            inner,
            head_scans: AtomicUsize::new(0),
            in_hook: AtomicBool::new(false),
            fail_write: AtomicBool::new(false),
            fail_ack: AtomicBool::new(false),
            fail_ack_probe: AtomicBool::new(false),
            fail_journal_read: AtomicBool::new(false),
            after_failed_ack: Mutex::new(None),
            before_evidence_probe: Mutex::new(None),
            on_head_scan: Mutex::new(None),
        }
    }

    fn set_hook(
        &self,
        prefix: &'static [u8],
        hook: impl Fn(usize, &MemoryEngine) -> Result<(), KError> + Send + Sync + 'static,
    ) {
        *self.on_head_scan.lock().unwrap() = Some((prefix, Arc::new(hook)));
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
        if key == b"meta/journal" && self.fail_journal_read.swap(false, Ordering::SeqCst) {
            return Err(KError::Store("injected journal read failure".into()));
        }
        if key.starts_with(b"me/") {
            let hook = self.before_evidence_probe.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(&self.inner)?;
            }
        }
        self.inner.get(key)
    }

    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.inner.scan(prefix)?;
        let hook = self.on_head_scan.lock().unwrap().clone();
        if let Some((_, hook)) = hook.filter(|(watched, _)| *watched == prefix) {
            if !self.in_hook.swap(true, Ordering::SeqCst) {
                let n = self.head_scans.fetch_add(1, Ordering::SeqCst) + 1;
                let result = hook(n, &self.inner);
                self.in_hook.store(false, Ordering::SeqCst);
                result?;
            }
        }
        Ok(rows)
    }

    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        if self.fail_write.swap(false, Ordering::SeqCst) {
            return Err(KError::Store("injected policy commit failure".into()));
        }
        self.inner.write_batch(batch)?;
        if batch.puts.iter().any(|(key, _)| key == b"meta/journal")
            && self.fail_ack.swap(false, Ordering::SeqCst)
        {
            if let Some(hook) = self.after_failed_ack.lock().unwrap().take() {
                hook(&self.inner)?;
            }
            if self.fail_ack_probe.swap(false, Ordering::SeqCst) {
                self.fail_journal_read.store(true, Ordering::SeqCst);
            }
            return Err(KError::Store(
                "injected replication acknowledgement failure".into(),
            ));
        }
        Ok(())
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
        hooked.set_hook(b"head/", |_, _| {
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
fn unrelated_erase_during_auth_load_preserves_append_parity() {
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

        // Erase an unrelated record after the auth snapshot is captured.
        let k_bg = k.clone_handle();
        let a_bg = a.clone();
        hooked.reset_count();
        hooked.set_hook(b"auth/head/", move |n, _engine| {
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
            .expect("erasing an unrelated record must preserve append");
        hooked.clear_hook();
        assert_eq!(res.inserted, 1);
        assert_eq!(res.deduplicated, 1);
        assert!(
            matches!(k.get(a.clone(), &victim).unwrap_err(), KError::NotFound(_)),
            "erased victim must remain gone"
        );
        assert!(hooked.count() > 0, "the erase hook must run");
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

        // The third auth scan is the replay receipt read.
        let k_bg = k.clone_handle();
        let a_bg = a.clone();
        hooked.reset_count();
        hooked.set_hook(b"auth/head/", move |n, _engine| {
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
        assert!(hooked.count() >= 3, "the replay erase hook must run");
    }
}

fn cleanup_marker_for_single_projection(engine: &dyn StorageEngine) -> Vec<u8> {
    let metadata = engine.scan(b"mm/").unwrap();
    assert_eq!(metadata.len(), 1);
    let scope = metadata[0].0.strip_prefix(b"mm/\x01").unwrap();
    assert_eq!(scope.len(), 36);
    [b"mx/".as_slice(), scope].concat()
}

#[test]
fn captured_indexed_append_retries_capacity_after_scoped_cleanup() {
    let (kernel, store, owner) = open_hooked_kernel(true);
    let records = vec![ev_record("source", "original", "keep this", 10)];
    kernel
        .append_memory_evidence(owner.clone(), "original", records.clone())
        .unwrap();
    promote_active(&kernel, &owner);

    let (key, mut raw) = store
        .scan(b"mc/")
        .unwrap()
        .into_iter()
        .find(|(key, _)| key.last() == Some(&(MemoryRecordClass::Evidence as u8)))
        .unwrap();
    assert_eq!(raw[0], 1);
    raw[1..9].copy_from_slice(&100_000u64.to_be_bytes());
    let mut fixture = WriteBatch::new();
    fixture.put(key, raw);
    store.write_batch(&fixture).unwrap();

    let marker = cleanup_marker_for_single_projection(&*store);
    let cleaner = kernel.clone_handle();
    let subject = owner.clone();
    *store.before_evidence_probe.lock().unwrap() = Some(Box::new(move |engine| {
        let mut fixture = WriteBatch::new();
        fixture.put(marker, vec![1]);
        engine.write_batch(&fixture)?;
        assert!(cleaner.reconcile_memory_identity_cleanup(&subject)?);
        Ok(())
    }));

    let duplicate = kernel
        .append_memory_evidence(owner, "new-batch", records)
        .unwrap();
    assert_eq!(duplicate.inserted, 0);
    assert_eq!(duplicate.deduplicated, 1);
    assert!(kernel.memory_identity_metrics().fence_retries > 0);
}

#[test]
fn captured_indexed_replay_survives_scoped_cleanup() {
    let (kernel, store, owner) = open_hooked_kernel(true);
    let records = vec![ev_record("source", "original", "keep this", 10)];
    let original = kernel
        .append_memory_evidence(owner.clone(), "replay", records.clone())
        .unwrap();
    promote_active(&kernel, &owner);
    let marker = cleanup_marker_for_single_projection(&*store);
    let cleaner = kernel.clone_handle();
    let subject = owner.clone();
    store.set_hook(b"auth/head/", move |count, engine| {
        if count == 1 {
            let mut fixture = WriteBatch::new();
            fixture.put(marker.clone(), vec![1]);
            engine.write_batch(&fixture)?;
            assert!(cleaner.reconcile_memory_identity_cleanup(&subject)?);
        }
        Ok(())
    });
    let head = kernel.journal_head().unwrap();
    let replayed = kernel
        .append_memory_evidence(owner, "replay", records)
        .unwrap();
    assert_eq!(replayed.inserted, original.inserted);
    assert_eq!(replayed.deduplicated, original.deduplicated);
    assert_eq!(kernel.journal_head().unwrap(), head);
    assert!(kernel.memory_identity_metrics().fence_retries > 0);
}

#[test]
fn erased_policy_during_auth_load_retries_the_snapshot() {
    for active in [false, true] {
        let (k, hooked, a) = open_hooked_kernel(active);
        k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
            .unwrap();
        if active {
            promote_active(&k, &a);
        }
        let policy = install_deny_policy(&k, "alice", "*", None);
        let writer = k.clone_handle();
        hooked.set_hook(b"auth/head/", move |n, _| {
            if n == 1 {
                writer.forget(
                    Subject::with_roles("root", &["admin"]),
                    &policy.koid,
                    ForgetMode::Erase,
                    None,
                    None,
                )?;
            }
            Ok(())
        });

        // A hit loads authorization before the writer lock on the indexed path.
        let before = k.memory_identity_metrics();
        let written = k
            .append_memory_evidence(
                a,
                "after-erase",
                vec![
                    ev_record("s", "e1", "ok", 1),
                    ev_record("s", "e2", "accepted", 2),
                ],
            )
            .unwrap();
        hooked.clear_hook();
        assert_eq!(written.inserted, 1);
        assert_eq!(written.deduplicated, 1);
        assert!(hooked.count() >= 2);
        if active {
            let after = k.memory_identity_metrics();
            assert!(after.indexed_probes > before.indexed_probes);
            assert_eq!(after.canonical_scans, before.canonical_scans);
        }
    }
}

#[test]
fn stable_missing_auth_version_and_scan_errors_fail_closed() {
    let (k, hooked, a) = open_hooked_kernel(true);
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();
    promote_active(&k, &a);
    let policy = install_deny_policy(&k, "alice", "write", None);
    let head = k.journal_head().unwrap();

    hooked.set_hook(b"auth/head/", |_, _| {
        Err(KError::Store("unrelated disk io error".into()))
    });
    let err = k
        .append_memory_evidence(
            a.clone(),
            "io-error",
            vec![ev_record("s", "e2", "blocked", 2)],
        )
        .unwrap_err();
    hooked.clear_hook();
    assert!(matches!(err, KError::Store(s) if s == "unrelated disk io error"));
    assert_eq!(hooked.count(), 1);
    assert_eq!(k.journal_head().unwrap(), head);

    let mut damage = WriteBatch::new();
    damage.del(
        [
            b"ko/".as_slice(),
            policy.koid.as_bytes(),
            &policy.commit_ts.to_be_bytes(),
        ]
        .concat(),
    );
    hooked.write_batch(&damage).unwrap();
    let err = k
        .append_memory_evidence(a, "corruption", vec![ev_record("s", "e2", "blocked", 2)])
        .unwrap_err();
    assert!(matches!(err, KError::Store(s) if s == "head points at missing version"));
    assert_eq!(k.journal_head().unwrap(), head);
}

#[test]
fn policy_retypes_in_both_write_paths_publish_and_survive_restart() {
    for transactional in [false, true] {
        let store = Arc::new(MemoryEngine::new());
        let clock = Arc::new(ManualClock::new(100_000));
        let k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
        let a = alice();
        k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
            .unwrap();
        let policy = install_deny_policy(&k, "alice", "write", None);
        let admin = Subject::with_roles("root", &["admin"]);
        let mut retype = RememberRequest::create(
            admin.clone(),
            Metadata {
                type_name: "aikoql:note".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        retype.koid = Some(policy.koid);
        retype.expected_version = Some(policy.version);
        let err = k
            .append_memory_evidence(
                a.clone(),
                "deny",
                vec![ev_record("s", "blocked", "blocked", 2)],
            )
            .unwrap_err();
        assert!(matches!(err, KError::AccessDenied { .. }));
        if transactional {
            k.transact(vec![TransactionOp::new(admin, retype)]).unwrap();
        } else {
            k.remember(retype).unwrap();
        }
        assert_eq!(
            k.append_memory_evidence(a.clone(), "allow", vec![ev_record("s", "e2", "ok", 3)])
                .unwrap()
                .inserted,
            1,
        );
        drop(k);
        let reopened = Kernel::open(store, clock, 43).unwrap();
        assert_eq!(
            reopened
                .append_memory_evidence(a, "after-reopen", vec![ev_record("s", "e3", "ok", 4)])
                .unwrap()
                .inserted,
            1,
        );
    }
}

#[test]
fn failed_policy_removal_keeps_the_committed_authorization() {
    let (k, hooked, a) = open_hooked_kernel(false);
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();
    let target = k
        .lookup_memory_identity_with_fallback(
            &a,
            MemoryRecordClass::Evidence,
            &event_identity_key("s", "e1"),
            1,
            &KEY_V1,
        )
        .unwrap()
        .koid
        .unwrap();
    let policy = install_deny_policy(&k, "alice", "read", None);
    let admin = Subject::with_roles("root", &["admin"]);
    // The failed write leaves both the stored policy and the in-memory
    // policy view intact. The journal must also stay at its old head.
    let before = k.journal_head().unwrap();
    hooked.fail_write.store(true, Ordering::SeqCst);
    let err = k
        .forget(
            admin.clone(),
            &policy.koid,
            ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, KError::Store(s) if s == "injected policy commit failure"));
    assert_eq!(k.journal_head().unwrap(), before);
    assert_eq!(
        k.get(admin.clone(), &policy.koid).unwrap().version,
        policy.version
    );
    assert!(matches!(
        k.get(a.clone(), &target),
        Err(KError::AccessDenied { .. })
    ));
    k.forget(admin, &policy.koid, ForgetMode::Tombstone, None, None)
        .unwrap();
    assert!(k.get(a, &target).is_ok());
}

#[test]
fn lifecycle_delete_removes_a_policy_from_the_live_cache() {
    let (k, _, a) = open_hooked_kernel(false);
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();
    let policy = install_deny_policy(&k, "alice", "write", None);
    let admin = Subject::with_roles("root", &["admin"]);
    for to in [
        LifecycleState::Active,
        LifecycleState::Verified,
        LifecycleState::Archived,
    ] {
        k.evolve(admin.clone(), &policy.koid, to, Origin::System, None, None)
            .unwrap();
    }
    let err = k
        .append_memory_evidence(
            a.clone(),
            "denied",
            vec![ev_record("s", "blocked", "blocked", 2)],
        )
        .unwrap_err();
    assert!(matches!(err, KError::AccessDenied { .. }));
    k.evolve(
        admin,
        &policy.koid,
        LifecycleState::Deleted,
        Origin::System,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        k.append_memory_evidence(a, "after-delete", vec![ev_record("s", "e2", "ok", 3)])
            .unwrap()
            .inserted,
        1
    );
}

#[test]
fn writable_open_reconciles_missing_and_stale_auth_pointers() {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(100_000));
    let k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
    let policy = install_deny_policy(&k, "alice", "write", None);
    drop(k);

    // Reopen a store whose previous writer persisted the policy but no auth pointer.
    let key = [b"auth/head/".as_slice(), policy.koid.as_bytes()].concat();
    let pin = store.get(&key).unwrap().unwrap();
    let mut legacy = WriteBatch::new();
    legacy.del(key.clone());
    store.write_batch(&legacy).unwrap();

    let k = Kernel::open(store.clone(), clock.clone(), 43).unwrap();
    let a = alice();
    let err = k
        .append_memory_evidence(
            a.clone(),
            "denied",
            vec![ev_record("s", "blocked", "blocked", 1)],
        )
        .unwrap_err();
    assert!(matches!(err, KError::AccessDenied { .. }));
    k.forget(
        Subject::with_roles("root", &["admin"]),
        &policy.koid,
        ForgetMode::Erase,
        None,
        None,
    )
    .unwrap();
    drop(k);

    // Older writers could also leave a pointer behind when they erased a policy.
    let mut legacy = WriteBatch::new();
    legacy.put(key, pin);
    store.write_batch(&legacy).unwrap();
    let k = Kernel::open(store, clock, 44).unwrap();
    assert_eq!(
        k.append_memory_evidence(a, "after-reopen", vec![ev_record("s", "e1", "ok", 2)])
            .unwrap()
            .inserted,
        1
    );
}

#[test]
fn policy_commit_with_failed_ack_publishes_or_fences_authorization() {
    for (policy_change, probe_fails) in [(true, false), (true, true), (false, true)] {
        let (k, hooked, a) = open_hooked_kernel(false);
        k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
            .unwrap();
        let target = k
            .lookup_memory_identity_with_fallback(
                &a,
                MemoryRecordClass::Evidence,
                &event_identity_key("s", "e1"),
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .unwrap();
        assert!(k.get(a.clone(), &target).is_ok());
        let seq = k.journal_head().unwrap().0;
        hooked.fail_ack.store(true, Ordering::SeqCst);
        hooked.fail_ack_probe.store(probe_fails, Ordering::SeqCst);
        let req = RememberRequest::create(
            a.clone(),
            Metadata {
                type_name: "aikoql:note".into(),
                tenant: a.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
        );
        let lost_ack = if policy_change {
            deny_policy_request("alice", "read", None)
        } else {
            req.clone()
        };
        let err = k.remember(lost_ack).unwrap_err();
        assert_eq!(k.journal_head().unwrap().0, seq + 1);
        let read = k.get(a.clone(), &target).unwrap_err();
        if probe_fails {
            assert!(
                matches!(err, KError::Store(s) if s.starts_with("journal commit outcome is unknown"))
            );
            assert!(matches!(read, KError::Store(s) if s == "journal commit outcome is unknown"));
            assert!(k.remember(req).is_err());
            let err = k.reason(&a, "aikoql:note", Default::default()).unwrap_err();
            assert!(matches!(err, KError::Store(s) if s == "journal commit outcome is unknown"));
            assert!(
                matches!(k.catch_up(), Err(KError::Store(s)) if s == "journal commit outcome is unknown")
            );
            assert_eq!(k.journal_head().unwrap().0, seq + 1);
        } else {
            assert!(
                matches!(err, KError::Store(s) if s == "injected replication acknowledgement failure")
            );
            assert!(matches!(read, KError::AccessDenied { .. }));
            assert_eq!(k.remember(req).unwrap().journal_seq, seq + 2);
        }
    }
}

#[test]
fn authorization_review_journal_preserves_locally_committed_events_after_lost_ack() {
    use aikoql_kernel::knowledge::kom::EventKind;

    for (operation, expected) in [
        ("remember", EventKind::Created),
        ("transaction", EventKind::Created),
        ("erase", EventKind::Forgotten),
        ("audit", EventKind::Audit),
    ] {
        let (k, hooked, alice) = open_hooked_kernel(false);
        let note = || {
            RememberRequest::create(
                alice.clone(),
                Metadata {
                    type_name: "aikoql:note".into(),
                    tenant: alice.tenant.clone(),
                    schema_version: 1,
                    tags: vec![],
                },
            )
        };
        let victim = (operation == "erase").then(|| k.remember(note()).unwrap().koid);
        let previous = k.journal_head().unwrap();
        hooked.fail_ack.store(true, Ordering::SeqCst);
        let err = match operation {
            "remember" => k.remember(note()).map(|_| ()),
            "transaction" => k
                .transact(vec![
                    TransactionOp::new(alice.clone(), note()),
                    TransactionOp::new(alice.clone(), note()),
                ])
                .map(|_| ()),
            "erase" => k
                .forget(
                    alice.clone(),
                    &victim.unwrap(),
                    ForgetMode::Erase,
                    None,
                    None,
                )
                .map(|_| ()),
            "audit" => k
                .reason(&alice, "aikoql:note", Default::default())
                .map(|_| ()),
            _ => unreachable!(),
        }
        .unwrap_err();
        assert!(
            matches!(err, KError::Store(s) if s == "injected replication acknowledgement failure"),
            "{operation}",
        );
        if operation == "audit" {
            assert!(k.jobs().unwrap().is_empty());
        }
        let proof = k.prove_export().unwrap();
        let delta = if operation == "transaction" { 2 } else { 1 };
        assert_eq!(proof.journal_seq, previous.0 + delta, "{operation}");
        let committed_without_ack = &proof.events[(previous.0 as usize)..];
        assert_eq!(committed_without_ack.len() as u64, delta);
        assert!(committed_without_ack
            .iter()
            .all(|event| event.kind == expected));
        assert_eq!(committed_without_ack[0].prev_audit_hash, previous.1);
        assert!(committed_without_ack
            .windows(2)
            .all(|events| events[1].prev_audit_hash == events[0].audit_hash));
        let last = committed_without_ack.last().unwrap();

        let policy = install_deny_policy(&k, "alice", "write", None);
        assert_eq!(policy.journal_seq, last.seq + 1, "{operation}");
        let events = k.prove_export().unwrap().events;
        assert_eq!(
            events[previous.0 as usize].audit_hash,
            committed_without_ack[0].audit_hash
        );
        assert_eq!(events[(last.seq - 1) as usize].audit_hash, last.audit_hash);
        assert_eq!(
            events[(policy.journal_seq - 1) as usize].prev_audit_hash,
            last.audit_hash
        );
    }
}

#[test]
fn authorization_review_rejects_missing_and_stale_policy_pointers() {
    for damage_kind in ["missing pointer", "stale pointer", "missing manifest"] {
        let (k, hooked, alice) = open_hooked_kernel(false);
        let previous = install_deny_policy(&k, "bob", "write", None);
        let key = [b"auth/head/".as_slice(), previous.koid.as_bytes()].concat();
        let old_pin = hooked.get(&key).unwrap().unwrap();
        let mut current = deny_policy_request("alice", "write", None);
        current.koid = Some(previous.koid);
        current.expected_version = Some(previous.version);
        k.remember(current).unwrap();
        let journal = k.journal_head().unwrap();

        let mut damage = WriteBatch::new();
        match damage_kind {
            "missing pointer" => damage.del(key),
            "stale pointer" => damage.put(key, old_pin),
            "missing manifest" => damage.del(b"auth/head/".to_vec()),
            _ => unreachable!(),
        }
        hooked.write_batch(&damage).unwrap();

        let err = k
            .append_memory_evidence(
                alice.clone(),
                "policy-from-damaged-index",
                vec![ev_record("s", "e1", "blocked", 1)],
            )
            .unwrap_err();
        assert!(matches!(err, KError::Store(s) if s == "authorization pin inventory mismatch"));
        let err = k
            .remember(deny_policy_request("carol", "write", None))
            .unwrap_err();
        assert!(matches!(err, KError::Store(s) if s == "authorization pin inventory mismatch"));
        assert_eq!(k.journal_head().unwrap(), journal);
    }
}

#[test]
fn authorization_review_rejects_malformed_pins_and_invalid_pinned_objects() {
    use aikoql_kernel::knowledge::codec::{decode_ko_wire, encode_ko_wire};

    for damage_kind in ["key", "value", "type", "version"] {
        let (k, hooked, alice) = open_hooked_kernel(false);
        let policy = install_deny_policy(&k, "alice", "write", None);
        let key = [b"auth/head/".as_slice(), policy.koid.as_bytes()].concat();
        let pin = hooked.get(&key).unwrap().unwrap();
        let journal = k.journal_head().unwrap();
        let mut damage = WriteBatch::new();
        match damage_kind {
            "key" => damage.put(b"auth/head/bad".to_vec(), pin),
            "value" => damage.put(key, vec![0]),
            "type" | "version" => {
                let key = [
                    b"ko/".as_slice(),
                    policy.koid.as_bytes(),
                    &policy.commit_ts.to_be_bytes(),
                ]
                .concat();
                let mut ko = decode_ko_wire(&hooked.get(&key).unwrap().unwrap()).unwrap();
                if damage_kind == "type" {
                    ko.metadata.type_name = "aikoql:note".into();
                } else {
                    ko.version += 1;
                }
                damage.put(key, encode_ko_wire(&ko));
            }
            _ => unreachable!(),
        }
        hooked.write_batch(&damage).unwrap();
        let err = k
            .append_memory_evidence(
                alice,
                "damaged-policy",
                vec![ev_record("s", "e1", "blocked", 1)],
            )
            .unwrap_err();
        match damage_kind {
            "key" => {
                assert!(matches!(err, KError::Codec(s) if s == "invalid authorization head key"))
            }
            "value" => assert!(
                matches!(err, KError::Codec(s) if s == "invalid authorization head version")
            ),
            _ => assert!(
                matches!(err, KError::Store(s) if s == "invalid authorization head version")
            ),
        }
        assert_eq!(k.journal_head().unwrap(), journal);
    }
}

#[test]
fn authorization_review_bounds_retry_when_each_pinned_policy_is_erased() {
    let (k, hooked, alice) = open_hooked_kernel(false);
    let policy = Mutex::new(install_deny_policy(&k, "alice", "write", None));
    let before = k.journal_head().unwrap().0;
    let writer = k.clone_handle();
    hooked.set_hook(b"auth/head/", move |_, _| {
        let mut policy = policy.lock().unwrap();
        writer.forget(
            Subject::with_roles("root", &["admin"]),
            &policy.koid,
            ForgetMode::Erase,
            None,
            None,
        )?;
        *policy = install_deny_policy(&writer, "alice", "write", None);
        Ok(())
    });
    let query = MemoryEvidenceQuery {
        text: "policy churn".into(),
        limit: 1,
        ..Default::default()
    };
    let err = k
        .search_memory_evidence_reference(alice.clone(), &query)
        .unwrap_err();
    hooked.clear_hook();
    assert!(matches!(err, KError::Store(s) if s == "head points at missing version"));
    assert_eq!(hooked.count(), 8);
    assert_eq!(k.journal_head().unwrap().0, before + 16);
    assert!(k.search_memory_evidence_reference(alice, &query).is_ok());
}

#[test]
fn authorization_review_stale_writer_cannot_reuse_a_durable_predecessor() {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(100_000));
    let writer = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
    let stale = Kernel::open(store, clock, 43).unwrap();
    let policy = install_deny_policy(&writer, "alice", "write", None);
    let journal = writer.journal_head().unwrap();

    let err = stale
        .remember(deny_policy_request("bob", "write", None))
        .unwrap_err();
    assert!(matches!(err, KError::Store(s) if s == "journal does not match the writer's head"));
    let proof = writer.prove_export().unwrap();
    assert_eq!((proof.journal_seq, proof.head_audit_hash), journal);
    let event = proof.events.last().unwrap();
    assert_eq!(event.seq, policy.journal_seq);
    assert_eq!(event.koid, policy.koid);
    assert_eq!(event.audit_hash, journal.1);
}

#[test]
fn authorization_review_locally_committed_schema_stays_active_after_lost_ack() {
    use aikoql_kernel::knowledge::codec::encode_schema;
    use aikoql_kernel::{PropertyTransform, Schema, SchemaMigration};

    for damage in [None, Some("missing"), Some("wrong type")] {
        let (k, hooked, alice) = open_hooked_kernel(false);
        k.register_schema(Schema::new("Item", 1).required_property("name", "Text"))
            .unwrap();
        let mut item = RememberRequest::create(
            alice.clone(),
            Metadata {
                type_name: "Item".into(),
                tenant: alice.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
        );
        item.properties
            .insert("name".into(), Value::Text("sample".into()));
        let old = k.remember(item.clone()).unwrap();
        let migration = SchemaMigration {
            schema: Schema::new("Item", 2)
                .required_property("name", "Text")
                .required_property("grade", "Text"),
            transforms: vec![PropertyTransform::SetDefault {
                property: "grade".into(),
                value: Value::Text("standard".into()),
            }],
        };
        if let Some(damage) = damage {
            *hooked.after_failed_ack.lock().unwrap() = Some(Box::new(move |engine| {
                let mut batch = WriteBatch::new();
                if damage == "missing" {
                    batch.del(b"sys/schema/Item".to_vec());
                } else {
                    batch.put(
                        b"sys/schema/Item".to_vec(),
                        encode_schema(&Schema::new("Other", 2)),
                    );
                }
                engine.write_batch(&batch)
            }));
        }
        hooked.fail_ack.store(true, Ordering::SeqCst);
        let err = k.apply_schema_migration(&alice, &migration).unwrap_err();
        if damage.is_some() {
            assert!(
                matches!(err, KError::Store(s) if s.starts_with("schema migration outcome is unknown"))
            );
            assert!(
                matches!(k.get(alice, &old.koid), Err(KError::Store(s)) if s == "journal commit outcome is unknown")
            );
            continue;
        }

        assert!(
            matches!(err, KError::Store(s) if s == "injected replication acknowledgement failure")
        );
        assert_eq!(k.get(alice, &old.koid).unwrap().metadata.schema_version, 2);

        item.metadata.schema_version = 2;
        assert!(k.remember(item.clone()).is_err());
        item.properties
            .insert("grade".into(), Value::Text("standard".into()));
        assert_eq!(k.remember(item).unwrap().journal_seq, old.journal_seq + 2);
    }
}
