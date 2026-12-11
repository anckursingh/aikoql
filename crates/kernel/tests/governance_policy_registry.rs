//! Governance policies: stable identities in a tenant scope, immutable versions the kernel numbers
//! and digests, retirement that never silently undoes itself, and publication that is refused
//! (`ONT-GOV-011`) when the policy it was validated against is no longer the one in force.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    policy_digest, policy_koid, DecisionInput, PolicyRef, Publication, GOVERNANCE_POLICY_TYPE,
};
use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
use aikoql_kernel::*;
use ontology_shop::*;
use std::collections::BTreeMap;
use std::sync::Arc;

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

fn def(rule: &str) -> Value {
    Value::Map(
        [("approvals".to_string(), Value::Text(rule.into()))]
            .into_iter()
            .collect(),
    )
}

fn publication(tenant: Option<&str>, policy: &str) -> Publication {
    Publication {
        context: admin(tenant).into(),
        koid: None,
        expected_version: 0,
        metadata: Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
        properties: shop().to_property_map(),
        security: None,
        note: None,
        decision: DecisionInput {
            kind: "publish".into(),
            policy: policy.into(),
            policy_version: 0,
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

#[test]
fn a_changed_definition_is_a_new_version_and_an_unchanged_one_is_not() {
    let k = kernel();
    let a = k
        .deploy_governance_policy(&admin(None), "two-person", def("2"))
        .unwrap();
    assert_eq!((a.policy_version, a.generation), (1, 1));
    assert_eq!(a.policy_digest, policy_digest(&def("2")));
    assert_eq!(
        k.deploy_governance_policy(&admin(None), "two-person", def("2"))
            .unwrap(),
        a,
        "redeploying the same definition changes nothing"
    );
    let b = k
        .deploy_governance_policy(&admin(None), "two-person", def("3"))
        .unwrap();
    assert_eq!((b.policy_version, b.generation), (2, 2));
    assert_ne!(b.policy_digest, a.policy_digest);
    assert_eq!(k.governance_policy(&admin(None), "two-person").unwrap(), b);
}

#[test]
fn a_retired_policy_stays_retired_until_a_new_version_is_deployed() {
    let k = kernel();
    let a = k
        .deploy_governance_policy(&admin(None), "two-person", def("2"))
        .unwrap();
    refused(
        k.retire_governance_policy(&admin(None), "two-person", a.generation + 1),
        "ONT-GOV-011",
    );
    let r = k
        .retire_governance_policy(&admin(None), "two-person", a.generation)
        .unwrap();
    assert_eq!(r.generation, 2);
    refused(
        k.governance_policy(&admin(None), "two-person"),
        "ONT-GOV-011",
    );
    refused(
        k.publish_ontology(publication(None, "two-person")),
        "ONT-GOV-011",
    );
    // the old definition again: a new version, never the retired one back
    let again = k
        .deploy_governance_policy(&admin(None), "two-person", def("2"))
        .unwrap();
    assert_eq!((again.policy_version, again.generation), (2, 3));
    assert_eq!(again.policy_digest, a.policy_digest);
}

#[test]
fn a_decision_records_the_policy_version_it_was_made_under() {
    let k = kernel();
    let p = k
        .deploy_governance_policy(&admin(None), "two-person", def("2"))
        .unwrap();
    let out = k.publish_ontology(publication(None, "two-person")).unwrap();
    let d = k.get(admin(None), &out.decision).unwrap();
    assert_eq!(
        d.properties.get("policy"),
        Some(&Value::Text("two-person".into()))
    );
    assert_eq!(d.properties.get("policy_version"), Some(&Value::Int(1)));
    assert_eq!(
        d.properties.get("policy_digest"),
        Some(&Value::Text(p.policy_digest.clone()))
    );
    assert_eq!(d.properties.get("policy_generation"), Some(&Value::Int(1)));
    // a built-in policy no one deployed is generation 0
    let out = k.publish_ontology(publication(None, "direct")).unwrap();
    let d = k.get(admin(None), &out.decision).unwrap();
    assert_eq!(d.properties.get("policy_generation"), Some(&Value::Int(0)));
}

#[test]
fn a_decision_validated_against_an_older_generation_is_refused() {
    let k = kernel();
    let a = k
        .deploy_governance_policy(&admin(None), "two-person", def("2"))
        .unwrap();
    k.deploy_governance_policy(&admin(None), "two-person", def("3"))
        .unwrap();
    let mut p = publication(None, "two-person");
    p.decision.expected_policy_generation = Some(a.generation);
    refused(k.publish_ontology(p), "ONT-GOV-011");
    assert!(
        k.scan_by_type(&admin(None), ONTOLOGY_TYPE)
            .unwrap()
            .is_empty(),
        "nothing was published"
    );
    // an unknown policy is never in force
    refused(
        k.publish_ontology(publication(None, "nobody")),
        "ONT-GOV-011",
    );
}

#[test]
fn a_policy_is_written_only_by_the_policy_operations() {
    let k = kernel();
    let a = k
        .deploy_governance_policy(&admin(None), "two-person", def("2"))
        .unwrap();
    let id = policy_koid(None, "two-person");
    let mut r = RememberRequest::update(
        admin(None),
        id,
        Metadata {
            type_name: GOVERNANCE_POLICY_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties.insert("definition".into(), def("0"));
    refused(k.remember(r.clone()), "ONT-GOV-009");
    refused(
        k.transact(vec![TransactionOp::new(r.context.clone(), r)]),
        "ONT-GOV-009",
    );
    refused(
        k.forget(admin(None), &id, ForgetMode::Tombstone, None, None),
        "ONT-GOV-009",
    );
    // a forged policy record under a new id is refused alike
    let mut forged = RememberRequest::create(
        admin(None),
        Metadata {
            type_name: GOVERNANCE_POLICY_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    forged.properties.insert("definition".into(), def("0"));
    refused(k.remember(forged), "ONT-GOV-009");
    assert_eq!(k.governance_policy(&admin(None), "two-person").unwrap(), a);
    // only an administrator deploys or retires
    let editor = Subject::with_roles("bob", &["editor"]);
    assert!(k
        .deploy_governance_policy(&editor, "two-person", def("9"))
        .is_err());
    assert!(k
        .retire_governance_policy(&editor, "two-person", a.generation)
        .is_err());
}

#[test]
fn a_policy_belongs_to_its_tenant() {
    let k = kernel();
    let a = k
        .deploy_governance_policy(&admin(Some("tenant-a")), "two-person", def("2"))
        .unwrap();
    assert_eq!(a.scope.as_deref(), Some("tenant-a"));
    refused(
        k.governance_policy(&admin(Some("tenant-b")), "two-person"),
        "ONT-GOV-011",
    );
    refused(
        k.publish_ontology(publication(Some("tenant-b"), "two-person")),
        "ONT-GOV-011",
    );
    // the same id in another tenant is its own policy
    let b = k
        .deploy_governance_policy(&admin(Some("tenant-b")), "two-person", def("5"))
        .unwrap();
    assert_ne!(
        policy_koid(Some("tenant-a"), "two-person"),
        policy_koid(Some("tenant-b"), "two-person")
    );
    assert_eq!((b.policy_version, b.generation), (1, 1));
    assert_eq!(
        k.governance_policy(&admin(Some("tenant-a")), "two-person")
            .unwrap(),
        a
    );
}

#[test]
fn the_digest_names_the_definition_and_nothing_else() {
    // seeded: equal definitions built in any key order share a digest; any one change moves it
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..500 {
        let n = 1 + (next() % 6) as usize;
        let pairs: Vec<(String, Value)> = (0..n)
            .map(|i| (format!("k{i}"), Value::Int((next() % 1000) as i64)))
            .collect();
        let forward: BTreeMap<String, Value> = pairs.iter().cloned().collect();
        let backward: BTreeMap<String, Value> = pairs.iter().rev().cloned().collect();
        let (f, b) = (Value::Map(forward.clone()), Value::Map(backward));
        assert_eq!(policy_digest(&f), policy_digest(&b));
        let mut changed = forward;
        let key = format!("k{}", next() as usize % n);
        let Some(Value::Int(v)) = changed.get(&key).cloned() else {
            unreachable!()
        };
        changed.insert(key, Value::Int(v + 1));
        assert_ne!(policy_digest(&f), policy_digest(&Value::Map(changed)));
    }
    let _ = PolicyRef::from_value(&Value::Null, None);
}
