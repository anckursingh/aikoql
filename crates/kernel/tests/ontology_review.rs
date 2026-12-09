//! Review of discovered proposals: a proposal never changes; its state is its newest recorded
//! decision. Decisions follow a fixed set of transitions, are made by a qualified person other
//! than the one who asked for the review, and never by an agent.

use aikoql_kernel::knowledge::governance::{Review, ReviewKind, DECIDES, DECISION_TYPE};
use aikoql_kernel::knowledge::proposal::{ProposalDef, ProposalKind, RunDef, PROPOSAL_TYPE};
use aikoql_kernel::*;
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

/// Records one proposal the way discovery does, and returns its id.
fn proposal(k: &Kernel, tenant: Option<&str>, container: &str) -> KOID {
    let run = RunDef {
        created_at: 1_000,
        proposal_count: 1,
        ..Default::default()
    };
    let p = ProposalDef {
        namespace: "sources".into(),
        kind: ProposalKind::Term,
        candidate: Value::Map(
            [("label".to_string(), Value::Text(container.into()))]
                .into_iter()
                .collect(),
        ),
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
    // readable by everyone, so the reviewer rules (not read access) decide who may review
    r.security = Some(SecurityDescriptor {
        owner: "discovery".into(),
        acl: vec![AclEntry {
            principal: "*".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    if let Ok(head) = k.get(who("admin", &["admin"], None), &id) {
        // a retry writes the same record again as its next version
        r.expected_version = Some(head.version);
    }
    k.transact_records(vec![TransactionOp::new(r.context.clone(), r)])
        .unwrap();
    id
}

fn review(k: &Kernel, s: Subject, target: KOID, kind: ReviewKind) -> KResult<String> {
    k.review(Review {
        context: s.into(),
        target,
        kind,
        rationale: Some("checked the source".into()),
        evidence: vec![],
    })
    .map(|r| r.state)
}

fn state(k: &Kernel, target: &KOID) -> String {
    k.review_state(&who("admin", &["admin"], None), target)
        .unwrap()
}

fn refused(r: KResult<String>, code: &str) {
    let e = r.expect_err(code).to_string();
    assert!(e.contains(code), "{code}: {e}");
}

#[test]
fn a_proposal_moves_through_review_and_never_changes() {
    let k = kernel();
    let p = proposal(&k, None, "turnover");
    let stored = k.get(who("admin", &["admin"], None), &p).unwrap();
    assert_eq!(state(&k, &p), "proposed");
    let alice = who("alice", &["admin"], None);
    let bob = who("bob", &["ontology-reviewer"], None);
    assert_eq!(
        review(&k, alice, p, ReviewKind::RequestReview).unwrap(),
        "review_required"
    );
    assert_eq!(state(&k, &p), "review_required");
    assert_eq!(review(&k, bob, p, ReviewKind::Approve).unwrap(), "approved");
    assert_eq!(state(&k, &p), "approved");
    let after = k.get(who("admin", &["admin"], None), &p).unwrap();
    assert_eq!(
        (after.version, &after.properties),
        (stored.version, &stored.properties)
    );
    let decisions: Vec<_> = k
        .inbound_edges(&p, Some(DECIDES))
        .unwrap()
        .into_iter()
        .map(|(_, d)| k.get(who("admin", &["admin"], None), &d).unwrap())
        .collect();
    assert_eq!(decisions.len(), 2);
    for d in &decisions {
        assert_eq!(d.metadata.type_name, DECISION_TYPE);
        assert_eq!(d.properties.get("target"), Some(&Value::Text(p.to_hex())));
        assert_eq!(
            d.properties.get("policy"),
            Some(&Value::Text("review".into()))
        );
    }
    let actors: Vec<_> = decisions
        .iter()
        .map(|d| d.properties.get("actor").cloned())
        .collect();
    assert!(actors.contains(&Some(Value::Text("alice".into()))));
    assert!(actors.contains(&Some(Value::Text("bob".into()))));
}

/// Stage 7: whoever asked for the review may not decide it.
#[test]
fn governance_stage_refuses_self_approval() {
    let k = kernel();
    let p = proposal(&k, None, "turnover");
    let alice = who("alice", &["admin"], None);
    review(&k, alice.clone(), p, ReviewKind::RequestReview).unwrap();
    refused(
        review(&k, alice.clone(), p, ReviewKind::Approve),
        "ONT-GOV-005",
    );
    refused(review(&k, alice, p, ReviewKind::Reject), "ONT-GOV-005");
    assert_eq!(state(&k, &p), "review_required");
    review(&k, who("bob", &["admin"], None), p, ReviewKind::Approve).unwrap();
}

#[test]
fn an_agent_never_approves_and_a_reviewer_needs_the_role() {
    let k = kernel();
    let p = proposal(&k, None, "turnover");
    refused(
        review(
            &k,
            who("bot", &["admin", "agent"], None),
            p,
            ReviewKind::Approve,
        ),
        "ONT-GOV-007",
    );
    refused(
        review(&k, who("carol", &["viewer"], None), p, ReviewKind::Approve),
        "ONT-GOV-004",
    );
    refused(
        review(&k, who("carol", &["viewer"], None), p, ReviewKind::Reject),
        "ONT-GOV-004",
    );
    assert_eq!(state(&k, &p), "proposed");
    // a proposal the reviewer cannot read cannot be reviewed either
    let hidden = {
        let run = RunDef::default();
        let mut d = ProposalDef {
            namespace: "sources".into(),
            kind: ProposalKind::Term,
            candidate: Value::Text("hidden".into()),
            method: "suggest_terms".into(),
            method_version: "1".into(),
            policy_version: "suggest_terms/1".into(),
            ..Default::default()
        };
        d.run = run.id(None);
        let id = d.id(None).unwrap();
        let mut r = RememberRequest::create(
            who("discovery", &["admin"], None),
            Metadata {
                type_name: PROPOSAL_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        r.koid = Some(id);
        r.properties = d.to_property_map();
        k.transact_records(vec![TransactionOp::new(r.context.clone(), r)])
            .unwrap();
        id
    };
    let e = review(
        &k,
        who("bob", &["ontology-reviewer"], None),
        hidden,
        ReviewKind::Approve,
    )
    .expect_err("cannot read it");
    assert!(matches!(e, KError::AccessDenied { .. }), "{e}");
}

#[test]
fn a_decision_must_follow_from_the_current_state() {
    let k = kernel();
    let p = proposal(&k, None, "turnover");
    let (alice, bob) = (who("alice", &["admin"], None), who("bob", &["admin"], None));
    review(&k, alice.clone(), p, ReviewKind::Reject).unwrap();
    refused(
        review(&k, bob.clone(), p, ReviewKind::Approve),
        "ONT-GOV-008",
    );
    review(&k, bob.clone(), p, ReviewKind::RequestReview).unwrap();
    review(&k, alice.clone(), p, ReviewKind::Approve).unwrap();
    refused(
        review(&k, bob.clone(), p, ReviewKind::Approve),
        "ONT-GOV-008",
    );
    refused(
        review(&k, bob.clone(), p, ReviewKind::RequestReview),
        "ONT-GOV-008",
    );
    // only a proposal is reviewed
    let note = k
        .remember(RememberRequest::create(
            alice.clone(),
            Metadata {
                type_name: "note".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        ))
        .unwrap()
        .koid;
    refused(review(&k, alice, note, ReviewKind::Approve), "ONT-GOV-008");
}

/// Discovery recording the same proposal again (a retry) never resets its decided state.
#[test]
fn a_retry_never_resets_a_decision() {
    let k = kernel();
    let p = proposal(&k, None, "turnover");
    review(&k, who("alice", &["admin"], None), p, ReviewKind::Approve).unwrap();
    let again = proposal(&k, None, "turnover");
    assert_eq!(again, p);
    assert_eq!(
        k.get(who("admin", &["admin"], None), &p).unwrap().version,
        2,
        "written again"
    );
    assert_eq!(state(&k, &p), "approved");
}

/// A decision lives in its proposal's tenant; another tenant cannot review it or read it.
#[test]
fn a_review_stays_in_its_tenant() {
    let k = kernel();
    let p = proposal(&k, Some("acme"), "turnover");
    let other = who("eve", &["admin"], Some("globex"));
    assert!(review(&k, other.clone(), p, ReviewKind::Approve).is_err());
    let acme = who("alice", &["admin"], Some("acme"));
    review(&k, acme, p, ReviewKind::Approve).unwrap();
    let (_, d) = k.inbound_edges(&p, Some(DECIDES)).unwrap().remove(0);
    let ko = k.get(who("admin", &["admin"], None), &d).unwrap();
    assert_eq!(ko.metadata.tenant.as_deref(), Some("acme"));
    assert!(k.get(other.clone(), &d).is_err());
    assert!(k.review_state(&other, &p).is_err());
}

/// A decision rests only on evidence its reviewer can read: another tenant's record, or an id
/// nothing was stored under, is refused the same way.
#[test]
fn a_review_rests_only_on_evidence_its_reviewer_reads() {
    let k = kernel();
    let p = proposal(&k, Some("acme"), "turnover");
    let theirs = proposal(&k, Some("globex"), "umsatz");
    let missing = KOID::from_hex("00000000271000000099000000c0ffee").unwrap();
    for evidence in [theirs, missing] {
        let r = k.review(Review {
            context: who("alice", &["editor"], Some("acme")).into(),
            target: p,
            kind: ReviewKind::RequestReview,
            rationale: None,
            evidence: vec![evidence],
        });
        assert!(matches!(r, Err(KError::NotFound(_))), "{r:?}");
    }
    assert_eq!(
        k.review_state(&who("admin", &["admin"], Some("acme")), &p)
            .unwrap(),
        "proposed"
    );
}
