//! PR 12 C5 (AIKOQL-007): a crosswalk enters the published ontology only through the adoption
//! of the approved identity proposal whose pair it is. An unapproved, mismatched or adoption-less
//! crosswalk is refused, and an unchanged crosswalk needs no re-adoption.

use aikoql_kernel::knowledge::governance::{
    DecisionInput, Publication, Published, Review, ReviewKind, DIRECT_POLICY,
};
use aikoql_kernel::knowledge::ontology::{
    CrosswalkDef, CrosswalkEndpoint, ONTOLOGY_TYPE, SCHEMA_VERSION,
};
use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, RunDef, PROPOSAL_TYPE};
use aikoql_kernel::*;
mod ontology_shop;
use ontology_shop::*;
use std::collections::BTreeMap;
use std::sync::Arc;

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xA1D0,
    )
    .unwrap()
}

fn who(name: &str, roles: &[&str], tenant: Option<&str>) -> Subject {
    let mut s = Subject::with_roles(name, roles);
    if let Some(t) = tenant {
        s = s.in_tenant(t);
    }
    s
}

fn everyone() -> Option<SecurityDescriptor> {
    Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "*".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    })
}

fn crosswalk(a: (&str, &str, &str, &str), b: (&str, &str, &str, &str)) -> CrosswalkDef {
    let e = |(class, source, container, field): (&str, &str, &str, &str)| CrosswalkEndpoint {
        class: class.into(),
        source: source.into(),
        container: container.into(),
        field: field.into(),
        extra: Default::default(),
    };
    CrosswalkDef {
        a: e(a),
        b: e(b),
        extra: Default::default(),
    }
}

/// The shop ontology with the given crosswalks, stored at the version the section requires.
fn def_with(crosswalks: Vec<CrosswalkDef>) -> OntologyDef {
    let mut def = shop();
    def.namespace = "sources".into();
    def.crosswalks = crosswalks;
    def.schema_version = (!def.crosswalks.is_empty()).then_some(SCHEMA_VERSION);
    def
}

fn publication(
    tenant: Option<&str>,
    koid: Option<KOID>,
    expected: u64,
    crosswalks: Vec<CrosswalkDef>,
    adopt: Option<KOID>,
) -> Publication {
    Publication {
        context: who("alice", &["editor"], tenant).into(),
        koid,
        expected_version: expected,
        metadata: Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
        properties: def_with(crosswalks).to_property_map(),
        security: everyone(),
        note: None,
        decision: DecisionInput {
            kind: if adopt.is_some() {
                "adopt".into()
            } else {
                "publish".into()
            },
            policy: DIRECT_POLICY.into(),
            policy_version: 1,
            rationale: None,
            evidence: vec![],
            evidence_versions: Default::default(),
            expected_policy_generation: None,
            proposal: adopt,
        },
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    }
}

fn publish(k: &Kernel, tenant: Option<&str>) -> Published {
    k.publish_ontology(publication(tenant, None, 0, vec![], None))
        .unwrap()
}

/// The C3 candidate shape: the unordered endpoint pair, no measured stats.
fn identity_proposal(k: &Kernel, tenant: Option<&str>) -> KOID {
    let run = RunDef {
        created_at: 1_000,
        proposal_count: 1,
        ..Default::default()
    };
    let endpoint = |source: &str, container: &str, field: &str| {
        Value::Map(BTreeMap::from([
            ("source".to_string(), Value::Text(source.into())),
            ("container".to_string(), Value::Text(container.into())),
            ("field".to_string(), Value::Text(field.into())),
        ]))
    };
    let p = ProposalDef {
        namespace: "sources".into(),
        kind: ProposalKind::Identity,
        candidate: Value::Map(BTreeMap::from([
            (
                "a".to_string(),
                endpoint("lgd", "lgd_district", "district_code"),
            ),
            (
                "b".to_string(),
                endpoint("udyam", "udyam_units", "district_code"),
            ),
        ])),
        method: "identity_overlap".into(),
        method_version: "1".into(),
        policy_version: "identity_overlap/1".into(),
        created_at: 1_000,
        run: run.id(tenant),
        ..Default::default()
    };
    let id = p.id(tenant).unwrap();
    let mut r = RememberRequest::create(
        who("discovery", &["admin"], tenant),
        Metadata {
            type_name: PROPOSAL_TYPE.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
    );
    r.koid = Some(id);
    r.properties = p.to_property_map();
    r.security = everyone();
    k.transact_records(vec![TransactionOp::new(r.context.clone(), r)])
        .unwrap();
    id
}

fn approve(k: &Kernel, tenant: Option<&str>, p: KOID) {
    k.review(Review {
        context: who("alice", &["editor"], tenant).into(),
        target: p,
        kind: ReviewKind::RequestReview,
        rationale: Some("please check".into()),
        evidence: vec![],
    })
    .unwrap();
    k.review(Review {
        context: who("bob", &["ontology-reviewer"], tenant).into(),
        target: p,
        kind: ReviewKind::Approve,
        rationale: Some("checked the code lists".into()),
        evidence: vec![],
    })
    .unwrap();
}

fn head(k: &Kernel, koid: &KOID) -> KnowledgeObject {
    k.get(who("admin", &["admin"], None), koid).unwrap()
}

fn refused<T: std::fmt::Debug>(r: KResult<T>, code: &str) {
    let e = r.expect_err(code).to_string();
    assert!(e.contains(code), "{code}: {e}");
}

#[test]
fn an_approved_identity_proposal_is_adopted_into_crosswalks() {
    let k = kernel();
    let first = publish(&k, None);
    let p = identity_proposal(&k, None);
    approve(&k, None, p);
    let out = k
        .publish_ontology(publication(
            None,
            Some(first.koid),
            first.version,
            vec![crosswalk(
                ("Customer", "lgd", "lgd_district", "district_code"),
                ("Customer", "udyam", "udyam_units", "district_code"),
            )],
            Some(p),
        ))
        .unwrap();
    let def = OntologyDef::decode(&head(&k, &out.koid).properties).unwrap();
    assert_eq!(def.crosswalks.len(), 1);
    assert_eq!(def.crosswalks[0].a.source, "lgd");
    // an unchanged crosswalk in a later plain publish needs no re-adoption
    let again = k
        .publish_ontology(publication(
            None,
            Some(out.koid),
            out.version,
            def.crosswalks.clone(),
            None,
        ))
        .unwrap();
    let def2 = OntologyDef::decode(&head(&k, &again.koid).properties).unwrap();
    assert_eq!(def2.crosswalks, def.crosswalks);
}

#[test]
fn a_crosswalk_without_an_adoption_is_refused() {
    let k = kernel();
    let first = publish(&k, None);
    refused(
        k.publish_ontology(publication(
            None,
            Some(first.koid),
            first.version,
            vec![crosswalk(
                ("Customer", "lgd", "lgd_district", "district_code"),
                ("Customer", "udyam", "udyam_units", "district_code"),
            )],
            None,
        )),
        "ONT-GOV-008",
    );
}

#[test]
fn a_mismatched_or_unapproved_adoption_is_refused() {
    let k = kernel();
    let first = publish(&k, None);
    let p = identity_proposal(&k, None);
    // unapproved: the same pair, no approval yet
    refused(
        k.publish_ontology(publication(
            None,
            Some(first.koid),
            first.version,
            vec![crosswalk(
                ("Customer", "lgd", "lgd_district", "district_code"),
                ("Customer", "udyam", "udyam_units", "district_code"),
            )],
            Some(p),
        )),
        "ONT-GOV-008",
    );
    approve(&k, None, p);
    // mismatched: the adoption names the proposal, but the crosswalk is another pair
    refused(
        k.publish_ontology(publication(
            None,
            Some(first.koid),
            first.version,
            vec![crosswalk(
                ("Customer", "crm", "customers", "id"),
                ("Customer", "shop", "orders", "id"),
            )],
            Some(p),
        )),
        "ONT-GOV-008",
    );
    // two added crosswalks for one proposal
    refused(
        k.publish_ontology(publication(
            None,
            Some(first.koid),
            first.version,
            vec![
                crosswalk(
                    ("Customer", "lgd", "lgd_district", "district_code"),
                    ("Customer", "udyam", "udyam_units", "district_code"),
                ),
                crosswalk(
                    ("Customer", "crm", "customers", "id"),
                    ("Customer", "shop", "orders", "id"),
                ),
            ],
            Some(p),
        )),
        "ONT-GOV-008",
    );
}

#[test]
fn a_publication_over_a_note_with_crosswalk_properties_is_refused() {
    // the reviewer's hole: a crafted non-ontology record whose properties hold a crosswalk list,
    // retyped by a publication — the gate must treat its previous crosswalks as none
    let k = kernel();
    let first = publish(&k, None);
    let mut note = RememberRequest::create(
        who("alice", &["editor"], None),
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    note.properties = {
        let mut def = def_with(vec![crosswalk(
            ("Customer", "lgd", "lgd_district", "district_code"),
            ("Customer", "udyam", "udyam_units", "district_code"),
        )]);
        def.schema_version = None; // a note has no ontology schema version
        def.to_property_map()
    };
    let n = k.remember(note).unwrap().koid;
    refused(
        k.publish_ontology(publication(
            None,
            Some(n),
            1,
            vec![crosswalk(
                ("Customer", "lgd", "lgd_district", "district_code"),
                ("Customer", "udyam", "udyam_units", "district_code"),
            )],
            None,
        )),
        "ONT-GOV-008",
    );
    let _ = first;
}

#[test]
fn a_rollback_reinstates_a_crosswalk_and_a_removed_one_can_be_re_adopted() {
    let k = kernel();
    let first = publish(&k, None);
    let p = identity_proposal(&k, None);
    approve(&k, None, p);
    let cw = crosswalk(
        ("Customer", "lgd", "lgd_district", "district_code"),
        ("Customer", "udyam", "udyam_units", "district_code"),
    );
    let adopted = k
        .publish_ontology(publication(
            None,
            Some(first.koid),
            first.version,
            vec![cw.clone()],
            Some(p),
        ))
        .unwrap();
    // a removal: publish without the crosswalk
    let removed = k
        .publish_ontology(publication(
            None,
            Some(adopted.koid),
            adopted.version,
            vec![],
            None,
        ))
        .unwrap();
    // the rollback reinstates the adopted version, crosswalk included, without a new adoption
    let mut back = publication(
        None,
        Some(removed.koid),
        removed.version,
        vec![cw.clone()],
        None,
    );
    back.decision.kind = "rollback".into();
    back.rolled_back_from = Some(adopted.version);
    let back = k.publish_ontology(back).unwrap();
    let def = OntologyDef::decode(&head(&k, &back.koid).properties).unwrap();
    assert_eq!(
        def.crosswalks.len(),
        1,
        "the rollback reinstates the crosswalk"
    );
    // and the re-adoption: remove again, re-approve, adopt again
    let removed2 = k
        .publish_ontology(publication(
            None,
            Some(back.koid),
            back.version,
            vec![],
            None,
        ))
        .unwrap();
    k.review(Review {
        context: who("bob", &["ontology-reviewer"], None).into(),
        target: p,
        kind: ReviewKind::Approve,
        rationale: Some("re-approving after the removal".into()),
        evidence: vec![],
    })
    .unwrap();
    let again = k
        .publish_ontology(publication(
            None,
            Some(removed2.koid),
            removed2.version,
            vec![cw],
            Some(p),
        ))
        .unwrap();
    let def = OntologyDef::decode(&head(&k, &again.koid).properties).unwrap();
    assert_eq!(def.crosswalks.len(), 1, "the re-adoption works");
}
