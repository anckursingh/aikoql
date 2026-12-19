//! AG-13 — memory consolidation: near-duplicate KOs are merged by a
//! background job so the surface stays small without losing provenance.
//! The merge derives a new KO with `derived_from` edges to every source
//! (AG-13a: lineage kept) and deletes nothing — sources stay readable and
//! the journal records no Forgotten (AG-13c: only `forget` deletes).
//!
//! RED: `aikoql_scheduler::consolidate` and `ConsolidationJob` do not exist.

use aikoql_kernel::transaction::kernel::{KnowledgeContext, ManualClock, RememberRequest, Subject};
use aikoql_kernel::*;
use aikoql_scheduler::{consolidate, decay, ConsolidationJob, Decayed};
use std::sync::Arc;
use std::time::Duration;

/// Property-similarity gate for near-duplicates (0.8 = conservative).
const THRESHOLD: f64 = 0.8;

/// The session-memory TTL the decay leg uses (tests tick a ManualClock).
const SESSION_TTL_MS: u64 = 60_000;

/// Salience below this demotes a TTL-expired session memory.
const DEMOTE_BELOW: f64 = 0.5;

/// The job's subject: an unscoped admin — the only principal the kernel
/// lets read across tenants (auth T-55).
fn subject() -> Subject {
    Subject::with_roles("consolidation", &["admin"])
}

fn open(tag: &str) -> Kernel {
    let dir = std::env::temp_dir().join(format!("ag13-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let engine =
        Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(dir.to_str().unwrap()).unwrap());
    Kernel::open(engine, Arc::new(SystemClock), 0xA113).unwrap()
}

fn note(k: &Kernel, body: &str, tag: &str) -> KOID {
    let mut req = RememberRequest::create(
        KnowledgeContext::new(Subject::new("ag13")),
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("body".into(), Value::Text(body.into()));
    req.properties.insert("tag".into(), Value::Text(tag.into()));
    k.remember(req).unwrap().koid
}

/// A scope-tagged Memory KO — the shape the mcp remember tool stores.
/// The origin picks the authority: Human → human_approved (rank 10),
/// Agent → agent_derived (rank 2) — the kernel stamps the extension.
fn memory(k: &Kernel, scope: &str, origin: Origin) -> KOID {
    let mut req = RememberRequest::create(
        KnowledgeContext::new(Subject::new("ag13")),
        Metadata {
            type_name: "Memory".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.origin = origin;
    req.properties
        .insert("scope".into(), Value::Text(scope.into()));
    req.properties
        .insert("content".into(), Value::Text("session scratch".into()));
    k.remember(req).unwrap().koid
}

fn open_clocked(tag: &str) -> (Kernel, Arc<ManualClock>) {
    let dir = std::env::temp_dir().join(format!("ag13-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let engine =
        Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(dir.to_str().unwrap()).unwrap());
    let clock = Arc::new(ManualClock::new(1_000_000));
    (Kernel::open(engine, clock.clone(), 0xA113).unwrap(), clock)
}

#[test]
fn ag13a_lineage_kept() {
    let k = open("lineage");
    let a = note(&k, "sally works at acme corp as staff engineer", "who");
    let b = note(&k, "sally works at acme corp as a staff engineer", "who");
    let c = note(&k, "the office moves to the harbor in june", "where");
    let merged = consolidate(&k, &subject(), THRESHOLD).unwrap();
    assert_eq!(
        merged.len(),
        1,
        "one near-duplicate pair, one merge: {merged:?}"
    );
    // The merged KO carries the sources as inbound derived_from edges
    // (the index direction is source → derived).
    let inn = k
        .inbound_edges(&merged[0], Some(DERIVED_FROM))
        .unwrap_or_else(|e| panic!("no derived_from edges on the merged KO: {e}"));
    let mut sources: Vec<String> = inn.into_iter().map(|(_, id)| id.to_hex()).collect();
    sources.sort();
    assert_eq!(
        sources,
        vec![a.to_hex(), b.to_hex()],
        "the merged KO traces to both sources"
    );
    assert!(
        !sources.contains(&c.to_hex()),
        "the distinct note must not be a source"
    );
    // NewestWins: the merged properties carry the newest body.
    let merged_ko = k.get(KnowledgeContext::new(subject()), &merged[0]).unwrap();
    assert_eq!(
        merged_ko.properties.get("body"),
        Some(&Value::Text(
            "sally works at acme corp as a staff engineer".into()
        ))
    );
}

#[test]
fn ag13c_nothing_deleted() {
    let k = open("undelete");
    let a = note(&k, "sally works at acme corp as staff engineer", "who");
    let b = note(&k, "sally works at acme corp as a staff engineer", "who");
    let c = note(&k, "the office moves to the harbor in june", "where");
    let merged = consolidate(&k, &subject(), THRESHOLD).unwrap();
    assert_eq!(merged.len(), 1);
    let ctx = || KnowledgeContext::new(subject());
    for id in [a, b, c] {
        k.get(ctx(), &id)
            .unwrap_or_else(|e| panic!("{id} deleted by consolidation: {e}"));
    }
    let forgotten = k
        .journal()
        .unwrap()
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Forgotten))
        .count();
    assert_eq!(forgotten, 0, "only `forget` deletes");
    assert_eq!(
        k.scan_by_type(&subject(), "note").unwrap().len(),
        4,
        "3 sources + 1 merged — nothing removed"
    );
    // A second run must not merge the same pair again: the sources are
    // already derived_from sources (no duplicate merges, no growth).
    assert_eq!(
        consolidate(&k, &subject(), THRESHOLD).unwrap().len(),
        0,
        "consolidation is idempotent"
    );
}

#[test]
fn ag13_job_consolidates_on_cadence() {
    let k = open("job");
    let job = ConsolidationJob::start(&k, Duration::from_millis(50)).unwrap();
    note(&k, "sally works at acme corp as staff engineer", "who");
    note(&k, "sally works at acme corp as a staff engineer", "who");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while k.scan_by_type(&subject(), "note").unwrap().len() != 3
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    job.shutdown();
    assert_eq!(
        k.scan_by_type(&subject(), "note").unwrap().len(),
        3,
        "the job merged the near-duplicates on its cadence"
    );
}

#[test]
fn ag13_salience_stamped_at_remember() {
    let k = open("salience");
    // salience = recency × access × links × authority; the first three are
    // 1 at birth, so the stamp is the normalized authority rank.
    let koid = memory(&k, "session", Origin::Human); // rank 10
    let ko = k.get(KnowledgeContext::new(subject()), &koid).unwrap();
    assert_eq!(
        ko.extensions.get(KnowledgeObject::EXT_SALIENCE),
        Some(&Value::Float(1.0)),
        "remember stamps salience from the authority rank"
    );
    let agent = memory(&k, "session", Origin::Agent("ag13".into())); // rank 2
    let ko = k.get(KnowledgeContext::new(subject()), &agent).unwrap();
    assert_eq!(
        ko.extensions.get(KnowledgeObject::EXT_SALIENCE),
        Some(&Value::Float(0.2))
    );
    // The key is kernel-managed: a caller cannot mint it.
    let mut req = RememberRequest::create(
        KnowledgeContext::new(Subject::new("ag13")),
        Metadata {
            type_name: "Memory".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.extensions.insert("salience".into(), Value::Float(5.0));
    assert!(
        k.remember(req).is_err(),
        "caller-supplied salience is rejected"
    );
}

#[test]
fn ag13_access_refresh_bumps_salience() {
    let k = open("access");
    let koid = memory(&k, "shared", Origin::Agent("ag13".into())); // authority 0.2
    k.record_access(std::slice::from_ref(&koid));
    let r = k
        .refresh_salience(KnowledgeContext::new(subject()), &koid, 1, SESSION_TTL_MS)
        .unwrap()
        .unwrap();
    // recency ~1.0 × (1 + 1 access) × authority 0.2 × links 1 ≈ 0.4 (a few
    // real-clock ms of age shave the recency a hair)
    assert!((r - 0.4).abs() < 0.01, "salience {r} ≈ 0.4");
    let ko = k.get(KnowledgeContext::new(subject()), &koid).unwrap();
    assert_eq!(
        ko.extensions.get(KnowledgeObject::EXT_SALIENCE),
        Some(&Value::Float(r))
    );
    let version = ko.version;
    // A refresh with the same count writes nothing (no version churn).
    let r2 = k
        .refresh_salience(KnowledgeContext::new(subject()), &koid, 1, SESSION_TTL_MS)
        .unwrap();
    assert_eq!(r2, None);
    assert_eq!(
        k.get(KnowledgeContext::new(subject()), &koid)
            .unwrap()
            .version,
        version
    );
}

#[test]
fn ag13_decay_never_versions_a_tombstone() {
    let (k, clock) = open_clocked("decay-tombstone");
    let koid = memory(&k, "session", Origin::Agent("ag13".into()));
    k.record_access(std::slice::from_ref(&koid));
    clock.tick(SESSION_TTL_MS);
    k.forget(
        KnowledgeContext::new(subject()),
        &koid,
        ForgetMode::Tombstone,
        None,
        None,
    )
    .unwrap();
    let version = k
        .scan_heads()
        .unwrap()
        .into_iter()
        .find(|(id, ..)| *id == koid)
        .expect("the tombstone keeps its head")
        .1;
    // the count still names the record: decay refreshes nothing on its tombstone
    decay(&k, &subject(), SESSION_TTL_MS, DEMOTE_BELOW).expect("decay runs to the end");
    let head = k
        .scan_heads()
        .unwrap()
        .into_iter()
        .find(|(id, ..)| *id == koid)
        .expect("the tombstone keeps its head");
    assert_eq!(head.1, version, "the tombstone was versioned by decay");
}

#[test]
fn ag13d_decay_demotes_expired_low_salience_session_memories() {
    let (k, clock) = open_clocked("decay");
    let low = memory(&k, "session", Origin::Agent("ag13".into())); // authority 0.2
    let high = memory(&k, "session", Origin::Human); // authority 1.0
    let shared = memory(&k, "shared", Origin::Agent("ag13".into())); // per-scope: shared has no TTL
    clock.tick(SESSION_TTL_MS);
    let fresh = memory(&k, "session", Origin::Agent("ag13".into())); // young
    clock.tick(SESSION_TTL_MS / 2); // low/high/shared at 1.5×TTL, fresh at TTL/2
                                    // Access keeps hot memories alive — high was recalled once.
    k.record_access(std::slice::from_ref(&high));
    let demoted = decay(&k, &subject(), SESSION_TTL_MS, DEMOTE_BELOW)
        .unwrap()
        .demoted;
    assert_eq!(demoted, 1, "only the expired low-salience memory demotes");
    let status = |koid: &KOID| {
        k.get(KnowledgeContext::new(subject()), koid)
            .unwrap()
            .epistemic_status()
    };
    assert_eq!(status(&low), EpistemicStatus::Superseded);
    assert_ne!(
        status(&high),
        EpistemicStatus::Superseded,
        "high authority survives the TTL"
    );
    assert_ne!(
        status(&shared),
        EpistemicStatus::Superseded,
        "shared scope has no TTL"
    );
    assert_ne!(
        status(&fresh),
        EpistemicStatus::Superseded,
        "fresh session memory survives"
    );
    // Demotion is not deletion: every memory stays readable, no Forgotten.
    for id in [low, high, shared, fresh] {
        k.get(KnowledgeContext::new(subject()), &id).unwrap();
    }
    let forgotten = k
        .journal()
        .unwrap()
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Forgotten))
        .count();
    assert_eq!(forgotten, 0, "only `forget` deletes");
}

/// Proposal records are discovery's: two that look alike are two proposals, never merged into
/// one, and their being alike doesn't stop the job consolidating everything else.
#[test]
fn consolidation_leaves_discovery_records_alone() {
    use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, PROPOSAL_TYPE};
    let k = open("records");
    let ctx = KnowledgeContext::new(subject());
    let mut ids = Vec::new();
    let mut ops = Vec::new();
    for container in ["crm.customers", "crm.customer"] {
        let p = ProposalDef {
            namespace: "sources".into(),
            kind: ProposalKind::Identity,
            candidate: Value::Map(
                [("container".to_string(), Value::Text(container.into()))].into(),
            ),
            method: "suggest_identities".into(),
            method_version: "1".into(),
            policy_version: "suggest_identities/1".into(),
            created_at: 1,
            ..Default::default()
        };
        let id = p.id(None).unwrap();
        let mut r = RememberRequest::create(
            ctx.clone(),
            Metadata {
                type_name: PROPOSAL_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        r.koid = Some(id);
        r.properties = p.to_property_map();
        ops.push(TransactionOp::new(ctx.clone(), r));
        ids.push(id);
    }
    k.transact_records(ops).unwrap();
    let a = note(&k, "the quarterly report is due friday", "x");
    let b = note(&k, "the quarterly report is due friday", "x");

    let merged = consolidate(&k, &subject(), THRESHOLD).unwrap();
    assert_eq!(merged.len(), 1, "the notes still consolidate");
    for id in ids {
        let ko = k.get(ctx.clone(), &id).unwrap();
        assert_eq!(ko.version, 1);
        assert!(k.outbound_edges(&id, None).unwrap().is_empty());
    }
    let _ = (a, b);
}

/// A recall that surfaced a governed record (an ontology and the records its publication
/// stores) counts an access to it like any other. The decay job's salience refresh must leave
/// those records alone: the kernel refuses to version them outside publication, and one refusal
/// must not end the job for every other memory.
#[test]
fn decay_leaves_governed_records_alone() {
    let k = open("governed");
    let admin = KnowledgeContext::new(subject());
    let p = k
        .publish_ontology(knowledge::governance::Publication::direct(
            subject(),
            None,
            0,
            Metadata {
                type_name: knowledge::ontology::ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            OntologyDef {
                namespace: "ag13".into(),
                version: "1".into(),
                classes: [(
                    "Thing".to_string(),
                    ClassDef {
                        name: "Thing".into(),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }
            .to_property_map(),
        ))
        .unwrap();
    let governed = [p.koid, p.impact, p.decision, p.active];
    let before: Vec<KnowledgeObject> = governed
        .iter()
        .map(|id| k.get(admin.clone(), id).unwrap())
        .collect();
    let memory = memory(&k, "shared", Origin::Agent("ag13".into()));
    k.record_access(&governed);
    k.record_access(std::slice::from_ref(&memory));
    decay(&k, &subject(), SESSION_TTL_MS, DEMOTE_BELOW).expect("decay runs to the end");
    for b in before {
        assert_eq!(k.get(admin.clone(), &b.koid).unwrap(), b, "left as it was");
    }
    let m = k.get(admin.clone(), &memory).unwrap();
    assert!(
        m.extensions.contains_key(KnowledgeObject::EXT_SALIENCE),
        "the ordinary memory's salience was refreshed"
    );
}

#[test]
fn background_memory_jobs_leave_source_schema_versions_alone() {
    let k = open("source-schema-jobs");
    let admin = subject();
    let service = Subject::with_roles("source-discovery", &["admin"]).internal();
    let grant = SourceSchemaGrant::for_connector();
    let mut ids = Vec::new();
    for name in ["one", "two"] {
        let mut req = RememberRequest::create(
            service.clone(),
            Metadata {
                type_name: "aikoql:source-table".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("source".into(), Value::Text("crm".into()));
        req.properties
            .insert("name".into(), Value::Text(name.into()));
        req.properties
            .insert("body".into(), Value::Text("same schema".into()));
        req.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        ids.push(k.remember_source_schema(req, &grant).unwrap().koid);
    }
    let ordinary = memory(&k, "shared", Origin::Agent("ag13".into()));
    k.record_access(&ids);
    k.record_access(std::slice::from_ref(&ordinary));
    decay(&k, &admin, SESSION_TTL_MS, DEMOTE_BELOW).unwrap();
    note(&k, "duplicate", "x");
    note(&k, "duplicate", "x");
    assert_eq!(consolidate(&k, &admin, THRESHOLD).unwrap().len(), 1);
    for id in ids {
        assert_eq!(k.get(&admin, &id).unwrap().version, 1);
    }
    assert_eq!(k.get(&admin, &ordinary).unwrap().version, 2);
}

/// Two publications store near-identical decisions and impact reports (they differ in the
/// ontology they name). Consolidation must not try to merge governed records: the kernel
/// refuses it, and that refusal would end the run for every other type.
#[test]
fn consolidation_leaves_governed_records_alone() {
    let k = open("governed-merge");
    let admin = KnowledgeContext::new(subject());
    let mut governed = Vec::new();
    for ns in ["alpha", "beta"] {
        let p = k
            .publish_ontology(knowledge::governance::Publication::direct(
                subject(),
                None,
                0,
                Metadata {
                    type_name: knowledge::ontology::ONTOLOGY_TYPE.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                OntologyDef {
                    namespace: ns.into(),
                    version: "1".into(),
                    classes: [(
                        "Thing".to_string(),
                        ClassDef {
                            name: "Thing".into(),
                            ..Default::default()
                        },
                    )]
                    .into(),
                    ..Default::default()
                }
                .to_property_map(),
            ))
            .unwrap();
        governed.extend([p.koid, p.impact, p.decision, p.active]);
    }
    let before: Vec<KnowledgeObject> = governed
        .iter()
        .map(|id| k.get(admin.clone(), id).unwrap())
        .collect();
    note(&k, "the build uses cargo nextest", "x");
    note(&k, "the build uses cargo nextest", "x");
    let merged = consolidate(&k, &subject(), THRESHOLD).expect("consolidation runs to the end");
    assert_eq!(merged.len(), 1, "the ordinary duplicates still merge");
    for b in before {
        assert_eq!(k.get(admin.clone(), &b.koid).unwrap(), b, "left as it was");
    }
}

/// An access count is taken at recall and flushed at the next decay, so the record may be gone
/// by then (erased) or no longer the job's to touch (a deny policy deployed since). Neither may
/// end the pass: the count is skipped, an ordinary memory in the same batch still has its
/// salience refreshed, and an expired session memory is still demoted. Authorization is not
/// loosened: the denied record is left as it was.
#[test]
fn decay_skips_counts_for_erased_and_denied_records() {
    let (k, clock) = open_clocked("decay-gone");
    let erased = memory(&k, "session", Origin::Agent("ag13".into()));
    let restricted = |ty: &str| {
        let mut req = RememberRequest::create(
            KnowledgeContext::new(Subject::new("ag13")),
            Metadata {
                type_name: ty.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("body".into(), Value::Text("kept from the job".into()));
        k.remember(req).unwrap().koid
    };
    // denied outright, and readable by the job but not writable (the salience write is refused)
    let denied = restricted("restricted");
    let read_only = restricted("read-only");
    let ordinary = memory(&k, "session", Origin::Agent("ag13".into()));
    let stale = memory(&k, "session", Origin::Agent("ag13".into()));
    clock.tick(SESSION_TTL_MS + SESSION_TTL_MS / 2);
    k.record_access(&[erased, denied, read_only, ordinary]);
    k.forget(
        KnowledgeContext::new(subject()),
        &erased,
        ForgetMode::Erase,
        None,
        None,
    )
    .unwrap();
    let before = k
        .get(KnowledgeContext::new(Subject::new("ag13")), &denied)
        .unwrap();
    let read_only_before = k.get(KnowledgeContext::new(subject()), &read_only).unwrap();
    let ordinary_before = k.get(KnowledgeContext::new(subject()), &ordinary).unwrap();
    // the job runs as an admin, which an object's own ACL never restricts: only a deployed Deny
    // takes access away from it
    for (name, action, ty) in [
        ("keep-the-job-out", "*", "restricted"),
        ("job-reads-only", "write", "read-only"),
    ] {
        let mut policy = RememberRequest::create(
            KnowledgeContext::new(subject()),
            Metadata {
                type_name: "aikoql:policy".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        for (key, v) in [
            ("name", name),
            ("effect", "deny"),
            ("principal", "consolidation"),
            ("action", action),
            ("resource_type", ty),
        ] {
            policy.properties.insert(key.into(), Value::Text(v.into()));
        }
        k.remember(policy).unwrap();
    }

    let decayed = decay(&k, &subject(), SESSION_TTL_MS, DEMOTE_BELOW)
        .expect("a count for a record that is gone or denied does not end the pass");
    assert_eq!(
        decayed,
        Decayed {
            demoted: 1,
            skipped: 3
        }
    );
    let ordinary_after = k.get(KnowledgeContext::new(subject()), &ordinary).unwrap();
    assert_eq!(
        ordinary_after.version,
        ordinary_before.version + 1,
        "the ordinary memory's count in the same batch refreshed its salience"
    );
    assert_ne!(
        ordinary_after.extensions.get(KnowledgeObject::EXT_SALIENCE),
        ordinary_before
            .extensions
            .get(KnowledgeObject::EXT_SALIENCE)
    );
    assert_eq!(
        k.get(KnowledgeContext::new(subject()), &stale)
            .unwrap()
            .epistemic_status(),
        EpistemicStatus::Superseded,
        "the expired session memory was demoted"
    );
    assert_eq!(
        k.get(KnowledgeContext::new(Subject::new("ag13")), &denied)
            .unwrap(),
        before,
        "the denied record was left as it was"
    );
    assert_eq!(
        k.get(KnowledgeContext::new(subject()), &read_only).unwrap(),
        read_only_before,
        "the record the job may only read was left as it was"
    );
}

/// Decay needs a record's type, never its fields: a count for a record whose encrypted field does
/// not decrypt (damaged ciphertext, a key that no longer opens it) still gets its salience
/// refreshed, and the rest of the pass goes on.
#[test]
fn decay_reads_no_encrypted_field() {
    use aikoql_kernel::security::crypto::{Aes256Gcm, Crypto};
    use aikoql_kernel::security::envelope::Envelope;
    use aikoql_kernel::security::field_crypto::EncryptionPolicy;
    use aikoql_kernel::security::kms::LocalKms;
    let dir = std::env::temp_dir().join(format!("ag13-decay-crypt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let kms = LocalKms::new(dir.join("master.key").to_str().unwrap());
    let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
    let envelope = Arc::new(Envelope::init(&kms, "pw", crypto.clone()).unwrap());
    let engine = Arc::new(
        aikoql_storage_v2::AikoqlStorageEngineV2::open(dir.join("db").to_str().unwrap()).unwrap(),
    );
    let clock = Arc::new(ManualClock::new(1_000_000));
    let k = Kernel::open(engine, clock.clone(), 0xA113)
        .unwrap()
        .with_field_encryption(crypto, envelope)
        .unwrap();
    // stored before its type had a policy: a value with the ciphertext tag that no key opens
    let mut req = RememberRequest::create(
        KnowledgeContext::new(Subject::new("ag13")),
        Metadata {
            type_name: "Secret".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties.insert(
        "pin".into(),
        Value::Bytes(vec![0x01, 0xde, 0xad, 0xbe, 0xef]),
    );
    let damaged = k.remember(req).unwrap().koid;
    k.set_encryption_policy("Secret", EncryptionPolicy::new(["pin"]))
        .unwrap();
    assert!(
        k.get(KnowledgeContext::new(subject()), &damaged).is_err(),
        "control: a read of its fields fails"
    );
    let ordinary = memory(&k, "session", Origin::Agent("ag13".into()));
    let stale = memory(&k, "session", Origin::Agent("ag13".into()));
    clock.tick(SESSION_TTL_MS + SESSION_TTL_MS / 2);
    k.record_access(&[damaged, ordinary]);
    let head_version = || {
        k.scan_heads()
            .unwrap()
            .into_iter()
            .find(|head| head.0 == damaged)
            .unwrap()
            .1
    };
    let damaged_v = head_version();
    let decayed = decay(&k, &subject(), SESSION_TTL_MS, DEMOTE_BELOW)
        .expect("a field that does not decrypt does not end the pass");
    assert_eq!(
        decayed,
        Decayed {
            demoted: 1,
            skipped: 0
        }
    );
    assert_eq!(head_version(), damaged_v + 1, "its salience was refreshed");
    assert_eq!(
        k.get(KnowledgeContext::new(subject()), &stale)
            .unwrap()
            .epistemic_status(),
        EpistemicStatus::Superseded,
        "the expired session memory was demoted"
    );
}

/// The job's unscoped admin refreshes a tenant's record too: decay is a cross-tenant service, and
/// a tenant's access counts must not be skipped as "denied".
#[test]
fn decay_refreshes_a_tenant_record() {
    let k = open("decay-tenant");
    let mut ctx = KnowledgeContext::new(Subject::new("ag13").in_tenant("acme"));
    ctx.tenant = Some("acme".into());
    let mut req = RememberRequest::create(
        ctx,
        Metadata {
            type_name: "Memory".into(),
            tenant: Some("acme".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    req.origin = Origin::Agent("ag13".into());
    req.properties
        .insert("scope".into(), Value::Text("shared".into()));
    let koid = k.remember(req).unwrap().koid;
    let before = k
        .scan_heads()
        .unwrap()
        .into_iter()
        .find(|h| h.0 == koid)
        .unwrap()
        .1;
    k.record_access(std::slice::from_ref(&koid));
    assert_eq!(
        decay(&k, &subject(), SESSION_TTL_MS, DEMOTE_BELOW).unwrap(),
        Decayed {
            demoted: 0,
            skipped: 0
        },
        "the tenant's count is applied, not skipped"
    );
    let after = k
        .scan_heads()
        .unwrap()
        .into_iter()
        .find(|h| h.0 == koid)
        .unwrap()
        .1;
    assert_eq!(after, before + 1, "its salience was refreshed");
}
