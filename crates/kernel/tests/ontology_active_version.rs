//! The authoritative active version of an ontology is a kernel record per canonical identity
//! (tenant + namespace + ontology), moved by publication in the same commit as the version it
//! names. Concurrent activations leave exactly one authoritative version, rollback is an explicit
//! transition that keeps every version, and nothing but publication writes the record.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    active_pointer_koid, DecisionInput, Publication, Published, ACTIVE_ONTOLOGY_TYPE,
};
use aikoql_kernel::knowledge::ontology::{ClassDef, OntologyDef, ONTOLOGY_TYPE};
use aikoql_kernel::*;
use ontology_shop::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap()
}

fn admin(tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles("alice", &["admin"]);
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

fn with_class(name: &str) -> OntologyDef {
    let mut d = shop();
    d.classes.insert(
        name.into(),
        ClassDef {
            name: name.into(),
            ..Default::default()
        },
    );
    d
}

fn publication(
    tenant: Option<&str>,
    koid: Option<KOID>,
    expected: u64,
    def: &OntologyDef,
) -> Publication {
    Publication {
        context: admin(tenant).into(),
        koid,
        expected_version: expected,
        metadata: Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
        properties: def.to_property_map(),
        security: None,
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
    }
}

fn refused<T: std::fmt::Debug>(r: KResult<T>, code: &str) {
    let e = r.expect_err(code).to_string();
    assert!(e.contains(code), "{code}: {e}");
}

fn active(k: &Kernel, p: &Published) -> aikoql_kernel::knowledge::governance::ActiveOntology {
    k.active_ontology(&admin(None), &p.active)
        .unwrap()
        .expect("an active version")
}

#[test]
fn a_publication_moves_the_active_version_in_the_same_commit() {
    let k = kernel();
    let one = k
        .publish_ontology(publication(None, None, 0, &shop()))
        .unwrap();
    assert_eq!(
        one.active,
        active_pointer_koid(None, &shop().namespace, &one.koid)
    );
    let a = active(&k, &one);
    assert_eq!(
        (
            a.ontology,
            a.version,
            a.semantic_version.as_str(),
            a.transition.as_str(),
            a.decision,
            a.generation
        ),
        (
            one.koid,
            1,
            one.semantic_version.as_str(),
            "publish",
            one.decision,
            1
        )
    );
    let two = k
        .publish_ontology(publication(None, Some(one.koid), 1, &with_class("Refund")))
        .unwrap();
    assert_eq!(two.active, one.active, "one record per ontology");
    let a = active(&k, &two);
    assert_eq!((a.version, a.generation, a.decision), (2, 2, two.decision));
}

#[test]
fn a_rollback_is_an_explicit_transition_and_keeps_every_version() {
    let k = kernel();
    let one = k
        .publish_ontology(publication(None, None, 0, &shop()))
        .unwrap();
    k.publish_ontology(publication(None, Some(one.koid), 1, &with_class("Refund")))
        .unwrap();
    let mut back = publication(None, Some(one.koid), 2, &shop());
    back.decision.kind = "rollback".into();
    back.rolled_back_from = Some(1);
    let three = k.publish_ontology(back).unwrap();
    let a = active(&k, &three);
    assert_eq!(
        (a.version, a.transition.as_str(), a.generation),
        (3, "rollback", 3)
    );
    let versions: Vec<u64> = k
        .history(admin(None), &one.koid)
        .unwrap()
        .into_iter()
        .map(|(_, ko)| ko.version)
        .collect();
    assert_eq!(versions, vec![1, 2, 3], "every version stays readable");
}

#[test]
fn concurrent_publications_on_one_base_leave_one_authoritative_version() {
    for round in 0..20 {
        let k = Arc::new(kernel());
        let base = k
            .publish_ontology(publication(None, None, 0, &shop()))
            .unwrap();
        let n = 6;
        let gate = Arc::new(Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (k, gate) = (k.clone(), gate.clone());
                std::thread::spawn(move || {
                    let p = publication(
                        None,
                        Some(base.koid),
                        1,
                        &with_class(&format!("C{round}x{i}")),
                    );
                    gate.wait();
                    k.publish_ontology(p)
                })
            })
            .collect();
        let won: Vec<Published> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap().ok())
            .collect();
        assert_eq!(won.len(), 1, "round {round}: exactly one publication wins");
        let a = active(&k, &won[0]);
        assert_eq!(
            (a.version, a.generation, a.decision),
            (2, 2, won[0].decision)
        );
        // the winner reports exactly what it committed
        let head = k.get(admin(None), &base.koid).unwrap();
        assert_eq!(
            head.properties.get("semantic_version"),
            Some(&Value::Text(won[0].semantic_version.clone()))
        );
    }
}

#[test]
fn only_publication_writes_the_active_version() {
    let k = kernel();
    let one = k
        .publish_ontology(publication(None, None, 0, &shop()))
        .unwrap();
    let meta = Metadata {
        type_name: ACTIVE_ONTOLOGY_TYPE.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    };
    let mut r = RememberRequest::update(admin(None), one.active, meta.clone());
    r.properties.insert("version".into(), Value::Int(9));
    refused(k.remember(r.clone()), "ONT-GOV-009");
    refused(
        k.transact(vec![TransactionOp::new(r.context.clone(), r)]),
        "ONT-GOV-009",
    );
    refused(
        k.forget(admin(None), &one.active, ForgetMode::Tombstone, None, None),
        "ONT-GOV-009",
    );
    let mut forged = RememberRequest::create(admin(None), meta);
    forged.properties.insert("version".into(), Value::Int(9));
    refused(k.remember(forged), "ONT-GOV-009");
    assert_eq!(active(&k, &one).version, 1);
}

#[test]
fn the_namespace_is_part_of_the_identity() {
    let k = kernel();
    let one = k
        .publish_ontology(publication(None, None, 0, &shop()))
        .unwrap();
    let mut moved = shop();
    moved.namespace = "elsewhere".into();
    refused(
        k.publish_ontology(publication(None, Some(one.koid), 1, &moved)),
        "ONT-GOV-012",
    );
    assert_eq!(active(&k, &one).version, 1);
}

#[test]
fn an_active_version_belongs_to_its_tenant() {
    let k = kernel();
    let a = k
        .publish_ontology(publication(Some("tenant-a"), None, 0, &shop()))
        .unwrap();
    assert_eq!(
        a.active,
        active_pointer_koid(Some("tenant-a"), &shop().namespace, &a.koid)
    );
    assert!(
        k.active_ontology(&admin(Some("tenant-b")), &a.active)
            .is_err(),
        "another tenant never reads it"
    );
    assert_eq!(
        k.active_ontology(&admin(Some("tenant-a")), &a.active)
            .unwrap()
            .map(|x| x.version),
        Some(1)
    );
}

#[test]
fn a_reader_sees_the_version_and_its_activation_together() {
    let k = kernel();
    let one = k
        .publish_ontology(publication(None, None, 0, &shop()))
        .unwrap();
    let before = k.snapshot_now();
    k.publish_ontology(publication(None, Some(one.koid), 1, &with_class("Refund")))
        .unwrap();
    let after = k.snapshot_now();
    for (snap, want) in [(before, 1), (after, 2)] {
        let o = k.get_at(admin(None), &one.koid, snap).unwrap();
        let p = k.get_at(admin(None), &one.active, snap).unwrap();
        assert_eq!(o.version, want);
        assert_eq!(p.properties.get("version"), Some(&Value::Int(want as i64)));
    }
}

#[test]
fn a_retried_publication_returns_its_first_outcome() {
    let k = kernel();
    let mut p = publication(None, None, 0, &shop());
    p.idempotency_key = Some("save-1".into());
    let first = k.publish_ontology(p.clone()).unwrap();
    let again = k.publish_ontology(p).unwrap();
    assert_eq!(first, again);
    assert_eq!(
        k.scan_by_type(&admin(None), ONTOLOGY_TYPE).unwrap().len(),
        1
    );
    let mut other = publication(None, None, 0, &with_class("Refund"));
    other.idempotency_key = Some("save-1".into());
    assert!(
        k.publish_ontology(other).is_err(),
        "the key is spent on another body"
    );
    assert_eq!(active(&k, &first).version, 1);
}

#[test]
fn after_a_restart_the_active_version_and_its_ontology_still_agree() {
    // a publication is one atomic commit (a kill mid-commit is crash_kill.rs's d05); here the
    // committed pair and the retry key survive a reopen of a disk store
    let dir = std::env::temp_dir().join(format!(
        "aikoql_active_reopen_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let open = || {
        Kernel::open(
            Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&dir).expect("open store")),
            Arc::new(ManualClock::new(10_000)),
            0xC0FFEE,
        )
        .unwrap()
    };
    let mut second = publication(None, None, 1, &with_class("Refund"));
    second.idempotency_key = Some("save-2".into());
    let (one, two) = {
        let k = open();
        let one = k
            .publish_ontology(publication(None, None, 0, &shop()))
            .unwrap();
        second.koid = Some(one.koid);
        let two = k.publish_ontology(second.clone()).unwrap();
        (one, two)
    };
    let k = open();
    let a = active(&k, &two);
    let head = k.get(admin(None), &one.koid).unwrap();
    assert_eq!((a.ontology, a.version, a.generation), (one.koid, 2, 2));
    assert_eq!(head.version, a.version);
    assert_eq!(
        k.publish_ontology(second).unwrap(),
        two,
        "the retry key survives"
    );
    drop(k);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_ontology_without_a_namespace_is_in_the_default_one() {
    let k = kernel();
    let mut p = publication(None, None, 0, &shop());
    p.properties.remove("namespace");
    let one = k.publish_ontology(p.clone()).unwrap();
    assert_eq!(active(&k, &one).namespace, "default");
    assert_eq!(one.active, active_pointer_koid(None, "default", &one.koid));
    p.koid = Some(one.koid);
    p.expected_version = 1;
    p.properties = with_class("Refund").to_property_map();
    p.properties.remove("namespace");
    assert_eq!(active(&k, &k.publish_ontology(p).unwrap()).version, 2);
}
