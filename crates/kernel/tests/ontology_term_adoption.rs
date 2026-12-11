//! Adopting an approved term proposal: the term becomes a definition in a new ontology version,
//! published with a decision that names the proposal. Only an approved term proposal of the same
//! tenant and namespace is adopted, once, and adoption changes nothing else.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    term_id, Adoption, DecisionInput, Publication, Published, Review, ReviewKind,
};
use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, RunDef, PROPOSAL_TYPE};
use aikoql_kernel::*;
use ontology_shop::*;
use std::sync::Arc;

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

/// The shop ontology in the namespace discovery proposes terms for.
fn ontology() -> OntologyDef {
    let mut def = shop();
    def.namespace = "sources".into();
    def
}

fn publication(tenant: Option<&str>, koid: Option<KOID>, expected: u64) -> Publication {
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
        properties: ontology().to_property_map(),
        security: everyone(),
        note: None,
        decision: DecisionInput {
            kind: "publish".into(),
            policy: "direct".into(),
            policy_version: 1,
            rationale: None,
            evidence: vec![],
            evidence_versions: Default::default(),
            expected_policy_generation: None,
            proposal: None,
        },
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    }
}

fn publish(k: &Kernel, tenant: Option<&str>) -> Published {
    k.publish_ontology(publication(tenant, None, 0)).unwrap()
}

/// Records one proposal the way discovery does, and returns its id.
fn proposal(k: &Kernel, tenant: Option<&str>, kind: ProposalKind, term: &str) -> KOID {
    let run = RunDef {
        created_at: 1_000,
        proposal_count: 1,
        ..Default::default()
    };
    let candidate = Value::Map(
        [
            ("term".to_string(), Value::Text(term.into())),
            (
                "spellings".to_string(),
                Value::List(vec![
                    Value::Text("cust_id".into()),
                    Value::Text("customer_id".into()),
                ]),
            ),
        ]
        .into_iter()
        .collect(),
    );
    let p = ProposalDef {
        namespace: "sources".into(),
        kind,
        candidate,
        method: "suggest_terms".into(),
        method_version: "1".into(),
        policy_version: "suggest_terms/1".into(),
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

fn review(k: &Kernel, s: Subject, target: KOID, kind: ReviewKind) -> KResult<KOID> {
    k.review(Review {
        context: s.into(),
        target,
        kind,
        rationale: None,
        evidence: vec![],
    })
    .map(|r| r.decision)
}

/// Asks for a review and approves it; returns the approving decision.
fn approve(k: &Kernel, tenant: Option<&str>, p: KOID) -> KOID {
    review(
        k,
        who("alice", &["editor"], tenant),
        p,
        ReviewKind::RequestReview,
    )
    .unwrap();
    review(
        k,
        who("bob", &["ontology-reviewer"], tenant),
        p,
        ReviewKind::Approve,
    )
    .unwrap()
}

fn adopt(k: &Kernel, tenant: Option<&str>, ontology: KOID, p: KOID) -> KResult<Published> {
    k.adopt_term(Adoption {
        context: who("alice", &["editor"], tenant).into(),
        ontology,
        proposal: p,
        refers_to: SemanticRef::Class("Customer".into()),
        description: Some("the customer's identifier".into()),
        rationale: Some("seen in crm and shop".into()),
    })
}

fn head(k: &Kernel, koid: &KOID) -> KnowledgeObject {
    k.get(who("admin", &["admin"], None), koid).unwrap()
}

fn refused<T: std::fmt::Debug>(r: KResult<T>, code: &str) {
    let e = r.expect_err(code).to_string();
    assert!(e.contains(code), "{code}: {e}");
}

#[test]
fn the_term_id_is_well_formed() {
    assert_eq!(term_id("customer id"), "customer_id");
    assert_eq!(term_id("Order-Total"), "order-total");
    assert_eq!(term_id("2nd address"), "t_2nd_address");
    assert_eq!(term_id("  "), "t_");
    assert_eq!(term_id("préférence client"), "pr_f_rence_client");
    // seeded: whatever the term, the id is one the ontology accepts
    let mut seed = 0x7e3a_u64;
    for _ in 0..2000 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let len = (seed >> 58) as usize;
        let term: String = (0..len)
            .map(|i| char::from_u32(((seed >> (i % 50)) as u32) % 0x2FF).unwrap_or('x'))
            .collect();
        let id = term_id(&term);
        assert!(id.len() <= 128, "{term:?} -> {id:?}");
        assert!(id.starts_with(|c: char| c.is_ascii_alphabetic()), "{id:?}");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')),
            "{id:?}"
        );
    }
}

#[test]
fn an_approved_term_is_adopted_into_the_ontology() {
    let k = kernel();
    let o = publish(&k, None);
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    let stored = head(&k, &p);
    let approval = approve(&k, None, p);
    let out = adopt(&k, None, o.koid, p).unwrap();
    assert_eq!(out.version, o.version + 1);
    assert_eq!(
        out.semantic_version, "1.1.0",
        "a new term is a minor change"
    );

    let def = OntologyDef::from_property_map(&head(&k, &o.koid).properties).unwrap();
    let t = def
        .terms
        .iter()
        .find(|t| t.id == "customer_id")
        .expect("the term was added");
    assert_eq!(t.label, "customer id");
    assert_eq!(t.refers_to, SemanticRef::Class("Customer".into()));
    assert_eq!(t.description.as_deref(), Some("the customer's identifier"));
    let aliases: Vec<_> = t.aliases.iter().map(|a| a.text.as_str()).collect();
    assert_eq!(aliases, ["cust_id", "customer_id"]);
    assert!(
        t.evidence_refs.contains(&p.to_hex()),
        "{:?}",
        t.evidence_refs
    );
    assert_eq!(
        def.terms.len(),
        ontology().terms.len() + 1,
        "nothing else changed"
    );

    let d = head(&k, &out.decision);
    assert_eq!(d.properties.get("kind"), Some(&Value::Text("adopt".into())));
    assert_eq!(d.properties.get("proposal"), Some(&Value::Text(p.to_hex())));
    let Some(Value::List(evidence)) = d.properties.get("evidence") else {
        panic!("evidence")
    };
    for id in [p, approval] {
        assert!(evidence.contains(&Value::Text(id.to_hex())), "{evidence:?}");
    }
    assert_eq!(
        k.review_state(&who("admin", &["admin"], None), &p).unwrap(),
        "adopted"
    );
    let after = head(&k, &p);
    assert_eq!(
        (after.version, &after.properties),
        (stored.version, &stored.properties),
        "the proposal never changes"
    );
}

#[test]
fn only_an_approved_term_is_adopted() {
    let k = kernel();
    let o = publish(&k, None);
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    refused(adopt(&k, None, o.koid, p), "ONT-GOV-008");
    review(
        &k,
        who("alice", &["editor"], None),
        p,
        ReviewKind::RequestReview,
    )
    .unwrap();
    refused(adopt(&k, None, o.koid, p), "ONT-GOV-008");
    review(
        &k,
        who("bob", &["ontology-reviewer"], None),
        p,
        ReviewKind::Reject,
    )
    .unwrap();
    refused(adopt(&k, None, o.koid, p), "ONT-GOV-008");
    // a proposal of another kind is not a term
    let class = proposal(&k, None, ProposalKind::Class, "customer id");
    approve(&k, None, class);
    refused(adopt(&k, None, o.koid, class), "ONT-GOV-008");
    // the target must be an ontology
    let q = proposal(&k, None, ProposalKind::Term, "order total");
    approve(&k, None, q);
    assert!(adopt(&k, None, o.impact, q).is_err());
    assert_eq!(
        head(&k, &o.koid).version,
        o.version,
        "nothing was published"
    );
}

#[test]
fn an_adopted_proposal_is_final() {
    let k = kernel();
    let o = publish(&k, None);
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    approve(&k, None, p);
    adopt(&k, None, o.koid, p).unwrap();
    refused(adopt(&k, None, o.koid, p), "ONT-GOV-008");
    let bob = who("bob", &["ontology-reviewer"], None);
    refused(review(&k, bob, p, ReviewKind::Reject), "ONT-GOV-008");
    refused(
        review(
            &k,
            who("alice", &["editor"], None),
            p,
            ReviewKind::RequestReview,
        ),
        "ONT-GOV-008",
    );
}

/// The decision names the proposal and the kernel checks it: a direct publication that calls
/// itself an adoption but changes anything other than adding that one term is refused.
#[test]
fn an_adoption_changes_only_its_term() {
    let k = kernel();
    let o = publish(&k, None);
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    approve(&k, None, p);
    let mut def = ontology();
    def.terms.push(TermDef {
        id: term_id("customer id"),
        label: "customer id".into(),
        aliases: vec![],
        description: None,
        refers_to: SemanticRef::Class("Customer".into()),
        locale: None,
        domain: None,
        evidence_refs: vec![p.to_hex()],
        status: DefinitionStatus::Approved,
    });
    let as_adoption = |def: &OntologyDef| {
        let mut pb = publication(None, Some(o.koid), o.version);
        pb.properties = def.to_property_map();
        pb.decision.kind = "adopt".into();
        pb.decision.proposal = Some(p);
        pb
    };
    let mut more = def.clone();
    class(&mut more, "Invoice", &[]);
    refused(k.publish_ontology(as_adoption(&more)), "ONT-GOV-008");
    let mut other = ontology();
    other.terms.push(TermDef {
        id: "something_else".into(),
        ..def.terms.last().unwrap().clone()
    });
    refused(k.publish_ontology(as_adoption(&other)), "ONT-GOV-008");
    // an adoption that names no proposal, or a proposal that names no adoption
    let mut none = as_adoption(&def);
    none.decision.proposal = None;
    refused(k.publish_ontology(none), "ONT-GOV-008");
    let mut stray = publication(None, Some(o.koid), o.version);
    stray.decision.proposal = Some(p);
    refused(k.publish_ontology(stray), "ONT-GOV-008");
    // exactly the term is accepted
    k.publish_ontology(as_adoption(&def)).unwrap();
}

/// A proposal of one tenant is never adopted into another tenant's ontology.
#[test]
fn an_adoption_stays_in_its_tenant() {
    let k = kernel();
    let o = publish(&k, Some("acme"));
    let p = proposal(&k, Some("globex"), ProposalKind::Term, "customer id");
    approve(&k, Some("globex"), p);
    assert!(adopt(&k, Some("acme"), o.koid, p).is_err());
    // the kernel checks it even when the caller does not
    let mut def = ontology();
    def.terms.push(TermDef {
        id: term_id("customer id"),
        label: "customer id".into(),
        aliases: vec![],
        description: None,
        refers_to: SemanticRef::Class("Customer".into()),
        locale: None,
        domain: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Approved,
    });
    let mut pb = publication(Some("acme"), Some(o.koid), o.version);
    pb.properties = def.to_property_map();
    pb.decision.kind = "adopt".into();
    pb.decision.proposal = Some(p);
    refused(k.publish_ontology(pb), "ONT-GOV-008");
    assert_eq!(
        k.review_state(&who("admin", &["admin"], Some("globex")), &p)
            .unwrap(),
        "approved"
    );
}

/// An approval is of the proposal as it was reviewed. A proposal is stored under the id its
/// content names, so it cannot be changed in place; the changed content is another proposal,
/// with no review, and the first approval does not reach it.
#[test]
fn a_proposal_changed_after_its_approval_is_not_adopted() {
    let k = kernel();
    let o = publish(&k, None);
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    approve(&k, None, p);
    let mut changed = ProposalDef::from_property_map(&head(&k, &p).properties).unwrap();
    changed.candidate = Value::Map(
        [("term".to_string(), Value::Text("order total".into()))]
            .into_iter()
            .collect(),
    );
    let write = |koid: KOID, expected: Option<u64>| {
        let mut r = RememberRequest::update(
            who("discovery", &["admin"], None),
            koid,
            Metadata {
                type_name: PROPOSAL_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        r.expected_version = expected;
        r.properties = changed.to_property_map();
        r.security = everyone();
        k.transact_records(vec![TransactionOp::new(r.context.clone(), r)])
    };
    refused(write(p, None).map(|_| ()), "ONT-STRUCT-002");
    // the changed content is its own proposal: not approved, so not adopted
    let other = changed.id(None).unwrap();
    assert_ne!(other, p);
    write(other, Some(0)).unwrap();
    assert_eq!(
        k.review_state(&who("admin", &["admin"], None), &other)
            .unwrap(),
        "proposed"
    );
    refused(adopt(&k, None, o.koid, other), "ONT-GOV-008");
    assert_eq!(
        head(&k, &o.koid).version,
        o.version,
        "nothing was published"
    );
    // the reviewed proposal is unchanged and still adoptable on its approval
    adopt(&k, None, o.koid, p).unwrap();
    let def = OntologyDef::from_property_map(&head(&k, &o.koid).properties).unwrap();
    assert!(def.terms.iter().any(|t| t.label == "customer id"));
    assert!(!def.terms.iter().any(|t| t.label == "order total"));
}

// ---------------------------------------------------------------------------
// Evidence integrity: a decision names the exact versions of its evidence, and a publication whose
// evidence changed after it was checked is refused (`ONT-GOV-010`)
// ---------------------------------------------------------------------------

/// A plain record anyone may read, to cite as evidence.
fn evidence(k: &Kernel, tenant: Option<&str>, text: &str) -> KOID {
    let mut r = RememberRequest::create(
        who("alice", &["editor"], tenant),
        Metadata {
            type_name: "note".into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties.insert("text".into(), Value::Text(text.into()));
    r.security = everyone();
    k.remember(r).unwrap().koid
}

fn rewrite(k: &Kernel, e: KOID, text: &str) {
    let mut r = RememberRequest::update(
        who("alice", &["editor"], None),
        e,
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties.insert("text".into(), Value::Text(text.into()));
    k.remember(r).unwrap();
}

fn pins(k: &Kernel, decision: &KOID) -> Option<Value> {
    head(k, decision)
        .properties
        .get("evidence_versions")
        .cloned()
}

#[test]
fn a_decision_names_the_exact_version_of_its_evidence() {
    let k = kernel();
    let e = evidence(&k, None, "seen in crm");
    rewrite(&k, e, "seen in crm and shop");
    let mut p = publication(None, None, 0);
    p.decision.evidence = vec![e];
    let out = k.publish_ontology(p).unwrap();
    let want: std::collections::BTreeMap<String, Value> =
        [(e.to_hex(), Value::Int(2))].into_iter().collect();
    assert_eq!(pins(&k, &out.decision), Some(Value::Map(want)));
}

#[test]
fn evidence_changed_after_the_approval_blocks_the_adoption() {
    for forget in [false, true] {
        let k = kernel();
        let o = publish(&k, None);
        let p = proposal(&k, None, ProposalKind::Term, "customer id");
        review(
            &k,
            who("alice", &["editor"], None),
            p,
            ReviewKind::RequestReview,
        )
        .unwrap();
        let e = evidence(&k, None, "seen in crm");
        k.review(Review {
            context: who("bob", &["ontology-reviewer"], None).into(),
            target: p,
            kind: ReviewKind::Approve,
            rationale: None,
            evidence: vec![e],
        })
        .unwrap();
        if forget {
            k.forget(
                who("alice", &["editor"], None),
                &e,
                ForgetMode::Tombstone,
                None,
                None,
            )
            .unwrap();
        } else {
            rewrite(&k, e, "never seen");
        }
        refused(adopt(&k, None, o.koid, p), "ONT-GOV-010");
        assert_eq!(
            head(&k, &o.koid).version,
            o.version,
            "nothing was published"
        );
    }
}

#[test]
fn evidence_of_another_tenant_is_never_cited() {
    let k = kernel();
    let theirs = evidence(&k, Some("tenant-b"), "theirs");
    let mut p = publication(Some("tenant-a"), None, 0);
    p.decision.evidence = vec![theirs];
    assert!(k.publish_ontology(p).is_err());
}

// ---------------------------------------------------------------------------
// Governance policy: a proposal and its approval name the review policy they were made under, and
// an adoption after that policy changed is refused until the proposal is reviewed again
// ---------------------------------------------------------------------------

#[test]
fn a_proposal_names_the_review_policy_in_force_when_it_was_made() {
    let k = kernel();
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    let Some(Value::Map(m)) = head(&k, &p).properties.get("governance_policy").cloned() else {
        panic!("no governance_policy on {:?}", head(&k, &p).properties)
    };
    assert_eq!(m.get("policy_id"), Some(&Value::Text("review".into())));
    assert_eq!(m.get("expected_policy_generation"), Some(&Value::Int(0)));
}

#[test]
fn a_policy_changed_after_the_approval_needs_a_new_review() {
    let k = kernel();
    let o = publish(&k, None);
    let p = proposal(&k, None, ProposalKind::Term, "customer id");
    approve(&k, None, p);
    let review_policy = Value::Map(
        [("approvals".to_string(), Value::Text("2".into()))]
            .into_iter()
            .collect(),
    );
    k.deploy_governance_policy(&who("root", &["admin"], None), "review", review_policy)
        .unwrap();
    refused(adopt(&k, None, o.koid, p), "ONT-GOV-011");
    assert_eq!(
        head(&k, &o.koid).version,
        o.version,
        "nothing was published"
    );
    // reviewed again under the policy now in force: adopted
    review(
        &k,
        who("bob", &["ontology-reviewer"], None),
        p,
        ReviewKind::Reject,
    )
    .unwrap();
    approve(&k, None, p);
    adopt(&k, None, o.koid, p).unwrap();
}
