//! Enrichment never versions a governed record. The embedder's `attach_semantic` and the decay
//! job's `refresh_salience` commit a new version of an object outside the remember path, so the
//! kernel refuses both on the ontology, its impact report, its decision, its active-version record,
//! a certification and a governance policy (`ONT-GOV-009`). A governed record's version is the
//! compare-and-swap its editors name: a version only publication made would otherwise fail every
//! later save with a version conflict.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    policy_koid, Certification, CertificationKind, DecisionInput, Publication, Published,
    ACTIVE_ONTOLOGY_TYPE, CERTIFICATION_TYPE, DECISION_TYPE, GOVERNANCE_POLICY_TYPE, IMPACT_TYPE,
};
use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
use aikoql_kernel::*;
use ontology_shop::*;
use std::collections::BTreeMap;
use std::sync::Arc;

const DAY: u64 = 86_400_000;

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap()
}

fn who(name: &str, roles: &[&str], tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles(name, roles);
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

fn publish(k: &Kernel, tenant: Option<&str>) -> Published {
    k.publish_ontology(Publication {
        context: who("alice", &["editor"], tenant).into(),
        koid: None,
        expected_version: 0,
        metadata: Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
        properties: shop().to_property_map(),
        // everyone in the scope reads it, so a reviewer can certify its elements
        security: Some(SecurityDescriptor {
            owner: "alice".into(),
            acl: vec![AclEntry {
                principal: "*".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        }),
        note: None,
        decision: DecisionInput {
            kind: "publish".into(),
            policy: "direct".into(),
            policy_version: 1,
            rationale: None,
            evidence: vec![],
            evidence_versions: BTreeMap::new(),
            expected_policy_generation: None,
            proposal: None,
        },
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    })
    .expect("published")
}

/// One record of every governed type, in `tenant`.
fn governed(k: &Kernel, tenant: Option<&str>) -> Vec<KOID> {
    let p = publish(k, tenant);
    let cert = k
        .certify(Certification {
            context: who("bob", &["ontology-reviewer"], tenant).into(),
            ontology: p.koid,
            section: "metrics".into(),
            element: "revenue".into(),
            kind: CertificationKind::Certify,
            level: "gold".into(),
            rationale: None,
            evidence: vec![],
            valid_for_millis: 30 * DAY,
        })
        .expect("certified")
        .record;
    let admin = who("root", &["admin"], tenant);
    let rule = Value::Map(
        [("approvals".to_string(), Value::Text("2".into()))]
            .into_iter()
            .collect(),
    );
    k.deploy_governance_policy(&admin, "two-person", rule)
        .expect("policy deployed");
    let ids = vec![
        p.koid,
        p.impact,
        p.decision,
        p.active,
        cert,
        policy_koid(tenant, "two-person"),
    ];
    let types: Vec<String> = ids
        .iter()
        .map(|id| k.get(admin.clone(), id).unwrap().metadata.type_name)
        .collect();
    assert_eq!(
        types,
        [
            ONTOLOGY_TYPE,
            IMPACT_TYPE,
            DECISION_TYPE,
            ACTIVE_ONTOLOGY_TYPE,
            CERTIFICATION_TYPE,
            GOVERNANCE_POLICY_TYPE
        ],
        "one record of every governed type"
    );
    ids
}

fn block(model: &str, x: f32) -> SemanticBlock {
    SemanticBlock {
        embedding_model: Some(model.into()),
        embedding: Some(vec![x, 1.0 - x, 0.5]),
        confidence: None,
        source: Some("semantic-engine".into()),
        summary: None,
    }
}

fn note(k: &Kernel, tenant: Option<&str>, ty: &str) -> KOID {
    let mut r = RememberRequest::create(
        who("root", &["admin"], tenant),
        Metadata {
            type_name: ty.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties
        .insert("body".into(), Value::Text(format!("an ordinary {ty}")));
    k.remember(r).unwrap().koid
}

fn refused<T: std::fmt::Debug>(what: &str, r: KResult<T>) {
    let msg = r.expect_err(what).to_string();
    assert!(msg.contains("ONT-GOV-009"), "{what}: {msg}");
}

#[test]
fn enrichment_never_versions_a_governed_record() {
    let k = kernel();
    let ids = governed(&k, None);
    // the embedder runs as an admin service: the role does not open governed records to it
    let engine = Subject::with_roles("semantic-engine", &["admin"]);
    for id in &ids {
        let before = k.get(engine.clone(), id).unwrap();
        refused(
            "attach_semantic",
            k.attach_semantic(engine.clone(), *id, block("m", 0.3), None),
        );
        refused(
            "attach_semantic at the head version",
            k.attach_semantic(engine.clone(), *id, block("m", 0.3), Some(before.version)),
        );
        refused(
            "refresh_salience",
            k.refresh_salience(engine.clone(), id, 7, DAY),
        );
        assert_eq!(k.get(engine.clone(), id).unwrap(), before, "left as it was");
    }
    // an ordinary object still gets its vector, and its salience
    let n = note(&k, None, "Note");
    let r = k
        .attach_semantic(engine.clone(), n, block("m", 0.3), None)
        .expect("an ordinary object is enriched");
    assert_eq!(r.version, 2);
    assert!(k
        .refresh_salience(engine.clone(), &n, 7, DAY)
        .expect("an ordinary object's salience refreshes")
        .is_some());
}

/// Out of the caller's tenant, a governed record answers exactly like an id nothing was stored
/// under: the refusal does not say a governed record of another tenant exists.
#[test]
fn a_foreign_tenant_learns_nothing_from_the_refusal() {
    let k = kernel();
    let ids = governed(&k, Some("acme"));
    let stranger = who("mallory", &["admin"], Some("globex"));
    let unknown = KOID::from_hex("00000000271000000099000000c0ffee").unwrap();
    let shape = |e: KError, id: &KOID| e.to_string().replace(&id.to_hex(), "<koid>");
    let missing_attach = k
        .attach_semantic(stranger.clone(), unknown, block("m", 0.1), None)
        .expect_err("nothing is stored there");
    let missing_salience = k
        .refresh_salience(stranger.clone(), &unknown, 1, DAY)
        .expect_err("nothing is stored there");
    assert!(matches!(missing_attach, KError::NotFound(_)));
    let (missing_attach, missing_salience) = (
        shape(missing_attach, &unknown),
        shape(missing_salience, &unknown),
    );
    for id in &ids {
        let e = k
            .attach_semantic(stranger.clone(), *id, block("m", 0.1), None)
            .expect_err("a foreign record");
        assert!(matches!(e, KError::NotFound(_)), "{e}");
        assert_eq!(shape(e, id), missing_attach);
        let e = k
            .refresh_salience(stranger.clone(), id, 1, DAY)
            .expect_err("a foreign record");
        assert_eq!(shape(e, id), missing_salience);
    }
    // the owner tenant's own admin is refused as governed, and the record is unchanged
    let owner = who("root", &["admin"], Some("acme"));
    for id in &ids {
        let before = k.get(owner.clone(), id).unwrap();
        refused(
            "attach_semantic in the owner tenant",
            k.attach_semantic(owner.clone(), *id, block("m", 0.1), None),
        );
        assert_eq!(k.get(owner.clone(), id).unwrap(), before);
    }
}

/// Seeded fuzz over object types × enrichment calls: whatever the call, its arguments and the
/// caller, a governed record's head never moves, and an ordinary object's moves only by the
/// version a successful call reports.
#[test]
fn seeded_fuzz_governed_versions_never_move() {
    for seed in [1u64, 7, 0x5EED, 0xC0FFEE, 0xDEAD_BEEF] {
        let k = kernel();
        let mut pool: Vec<(KOID, bool, Option<&str>)> = Vec::new();
        for tenant in [None, Some("acme")] {
            for id in governed(&k, tenant) {
                pool.push((id, true, tenant));
            }
            for ty in ["Note", "Memory", "customer", "Document"] {
                pool.push((note(&k, tenant, ty), false, tenant));
            }
        }
        let admin = who("root", &["admin"], None);
        let snapshot: BTreeMap<KOID, KnowledgeObject> = pool
            .iter()
            .filter(|(_, g, _)| *g)
            .map(|(id, _, _)| (*id, k.get(admin.clone(), id).unwrap()))
            .collect();
        let mut s = seed;
        let mut next = |n: u64| {
            // xorshift64*: deterministic per seed
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        };
        let callers = [
            Subject::with_roles("semantic-engine", &["admin"]),
            who("root", &["admin"], Some("acme")),
            who("eve", &["editor"], None),
            who("mallory", &["admin"], Some("globex")),
        ];
        for step in 0..300 {
            let (id, is_governed, _) = pool[next(pool.len() as u64) as usize];
            let caller = callers[next(callers.len() as u64) as usize].clone();
            let head = k.get(admin.clone(), &id).unwrap().version;
            let expected = match next(4) {
                0 => None,
                1 => Some(head),
                2 => Some(head + 1),
                _ => Some(head.saturating_sub(1)),
            };
            let what = format!("seed {seed:#x} step {step} on {id:?}");
            let moved_to = match next(3) {
                0 => k
                    .attach_semantic(
                        caller,
                        id,
                        block(["m", "m2"][next(2) as usize], next(5) as f32 / 4.0),
                        expected,
                    )
                    .ok()
                    .map(|r| r.version),
                1 => k
                    .refresh_salience(caller, &id, next(50), 1 + next(10) * DAY)
                    .ok()
                    .flatten()
                    .map(|_| head + 1),
                _ => {
                    let mut r = RememberRequest::update(
                        caller,
                        id,
                        k.get(admin.clone(), &id).unwrap().metadata,
                    );
                    r.properties = k.get(admin.clone(), &id).unwrap().properties;
                    r.semantic = Some(block("m", 0.9));
                    r.expected_version = expected;
                    k.remember(r).ok().map(|r| r.version)
                }
            };
            let now = k.get(admin.clone(), &id).unwrap().version;
            if is_governed {
                assert_eq!(moved_to, None, "{what}: a governed call succeeded");
                assert_eq!(now, head, "{what}: a governed version moved");
            } else {
                assert_eq!(now, moved_to.unwrap_or(head), "{what}");
            }
        }
        for (id, before) in snapshot {
            assert_eq!(
                k.get(admin.clone(), &id).unwrap(),
                before,
                "seed {seed:#x}: {id:?}"
            );
        }
    }
}

/// The other writers that commit a version on the system's behalf (an operator's epistemic
/// transition, a schema migration that restamps every object of a type) refuse governed records
/// too, and leave them as they were. A migration that names a governed type fails whole.
#[test]
fn no_maintenance_writer_versions_a_governed_record() {
    let k = kernel();
    let ids = governed(&k, None);
    let admin = who("root", &["admin"], None);
    let before: Vec<KnowledgeObject> = ids
        .iter()
        .map(|id| k.get(admin.clone(), id).unwrap())
        .collect();
    for id in &ids {
        refused(
            "admin_transition_epistemic",
            k.admin_transition_epistemic(
                admin.clone(),
                id,
                EpistemicStatus::Superseded,
                Origin::System,
                None,
                None,
                Some("operator".into()),
            ),
        );
    }
    let mut migrations = 0;
    for b in &before {
        let ty = b.metadata.type_name.clone();
        // a schema registered for the type, then a migration that restamps its objects
        if k.register_schema(Schema::new(&ty, 1)).is_err() {
            continue; // no caller may register a schema for this type: nothing to migrate
        }
        let migration = SchemaMigration {
            schema: Schema::new(&ty, 2),
            transforms: vec![PropertyTransform::SetDefault {
                property: "migrated".into(),
                value: Value::Bool(true),
            }],
        };
        refused(
            &format!("schema migration of {ty}"),
            k.apply_schema_migration(&admin, &migration),
        );
        migrations += 1;
    }
    assert!(
        migrations > 0,
        "no governed type could be migrated: vacuous"
    );
    for b in before {
        assert_eq!(k.get(admin.clone(), &b.koid).unwrap(), b, "left as it was");
    }
}
