//! What governance never tells a caller who may not read it: another tenant's ontology history,
//! impact reports, decisions, certifications and review states, or even whether they exist.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    Certification, CertificationKind, DecisionInput, Publication, Published, Review, ReviewKind,
    CERTIFICATION_TYPE, DECISION_TYPE, IMPACT_TYPE,
};
use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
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

fn who(name: &str, roles: &[&str], tenant: &str) -> Subject {
    Subject::with_roles(name, roles).in_tenant(tenant)
}

/// Publishes `def` in `tenant`, readable by everyone in it.
fn publish(
    k: &Kernel,
    tenant: &str,
    koid: Option<KOID>,
    expected: u64,
    def: &OntologyDef,
) -> Published {
    k.publish_ontology(Publication {
        context: who("alice", &["editor"], tenant).into(),
        koid,
        expected_version: expected,
        metadata: Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: Some(tenant.into()),
            schema_version: 1,
            tags: vec![],
        },
        properties: def.to_property_map(),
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
            rationale: Some("acme's own reasons".into()),
            evidence: vec![],
            evidence_versions: Default::default(),
            expected_policy_generation: None,
            proposal: None,
        },
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    })
    .unwrap()
}

/// A tenant with a two-version ontology, a certification and its records.
fn acme(k: &Kernel) -> (Published, Published, KOID) {
    let first = publish(k, "acme", None, 0, &shop());
    let mut next = shop();
    class(&mut next, "Invoice", &[]);
    let second = publish(k, "acme", Some(first.koid), first.version, &next);
    let cert = k
        .certify(Certification {
            context: who("bob", &["ontology-reviewer"], "acme").into(),
            ontology: first.koid,
            section: "metrics".into(),
            element: "revenue".into(),
            kind: CertificationKind::Certify,
            level: "gold".into(),
            rationale: None,
            evidence: vec![],
            valid_for_millis: 1_000_000,
        })
        .unwrap()
        .record;
    (first, second, cert)
}

/// The error a caller gets for an id nothing was stored under.
fn absent<T: std::fmt::Debug>(r: KResult<T>) -> String {
    match r.expect_err("refused") {
        KError::NotFound(_) => "not found".into(),
        other => format!("{other}"),
    }
}

#[test]
fn another_tenant_reads_no_version_of_the_history() {
    let k = kernel();
    let (first, _, _) = acme(&k);
    let own = k
        .history(who("carol", &["viewer"], "acme"), &first.koid)
        .unwrap();
    assert_eq!(own.len(), 2, "the tenant reads every version");
    for eve in [
        who("eve", &["admin"], "globex"),
        who("eve", &["ontology-reviewer"], "globex"),
        who("eve", &["viewer"], "globex"),
    ] {
        assert!(
            matches!(k.history(eve, &first.koid), Err(KError::NotFound(_))),
            "another tenant must see the same missing-object error as get"
        );
    }
}

/// Inside the tenant, a reader the versions do not grant reads none of them either.
#[test]
fn a_reader_without_access_reads_no_version() {
    let k = kernel();
    let mut p = Publication::direct(
        who("alice", &["editor"], "acme"),
        None,
        0,
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: Some("acme".into()),
            schema_version: 1,
            tags: vec![],
        },
        shop().to_property_map(),
    );
    p.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![],
        classification: None,
    });
    let out = k.publish_ontology(p).unwrap();
    assert!(matches!(
        k.history(who("carol", &["viewer"], "acme"), &out.koid),
        Err(KError::AccessDenied { .. })
    ));
    for koid in [out.koid, out.impact, out.decision] {
        assert!(k.get(who("carol", &["viewer"], "acme"), &koid).is_err());
    }
}

/// Another tenant cannot tell a governed record exists: every read and every act answers as for
/// an id nothing was stored under.
#[test]
fn another_tenant_cannot_tell_a_record_exists() {
    let k = kernel();
    let (first, second, cert) = acme(&k);
    let nothing = KOID::from_hex("00000000271000000099000000c0ffee").unwrap();
    let eve = || who("eve", &["admin", "ontology-reviewer"], "globex");
    let expected = absent(k.get(eve(), &nothing));
    for koid in [first.koid, second.impact, second.decision, cert] {
        assert_eq!(absent(k.get(eve(), &koid)), expected, "{koid:?}");
    }
    let certify = |ontology: KOID| {
        k.certify(Certification {
            context: eve().into(),
            ontology,
            section: "metrics".into(),
            element: "revenue".into(),
            kind: CertificationKind::Revoke,
            level: String::new(),
            rationale: None,
            evidence: vec![],
            valid_for_millis: 0,
        })
    };
    assert_eq!(absent(certify(first.koid)), absent(certify(nothing)));
    assert_eq!(
        absent(k.certification(&eve(), &first.koid, "metrics", "revenue")),
        absent(k.certification(&eve(), &nothing, "metrics", "revenue"))
    );
    let review = |target: KOID| {
        k.review(Review {
            context: eve().into(),
            target,
            kind: ReviewKind::Approve,
            rationale: None,
            evidence: vec![],
        })
    };
    assert_eq!(absent(review(second.decision)), absent(review(nothing)));
    assert_eq!(
        absent(k.review_state(&eve(), &first.koid)),
        absent(k.review_state(&eve(), &nothing))
    );
    // a scan by type in another tenant lists none of them
    for ty in [
        ONTOLOGY_TYPE,
        IMPACT_TYPE,
        DECISION_TYPE,
        CERTIFICATION_TYPE,
    ] {
        assert!(
            k.scan_by_type(&eve(), ty)
                .unwrap()
                .iter()
                .all(|ko| ko.metadata.tenant.as_deref() != Some("acme")),
            "{ty}"
        );
    }
    // and the edges into acme's ontology name nothing another tenant can read
    for (_, from) in k.inbound_edges(&first.koid, None).unwrap() {
        assert!(k.get(eve(), &from).is_err());
    }
}

/// A record another tenant may not read is never named in what it can read: its own impact
/// report's evidence and dependents name only its own records.
#[test]
fn a_decision_never_carries_another_tenants_evidence() {
    let k = kernel();
    let (first, _, _) = acme(&k);
    let theirs = publish(&k, "globex", None, 0, &shop());
    let mut p = Publication::direct(
        who("alice", &["editor"], "globex"),
        Some(theirs.koid),
        theirs.version,
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: Some("globex".into()),
            schema_version: 1,
            tags: vec![],
        },
        shop().to_property_map(),
    );
    // naming acme's records as evidence is refused: the caller cannot read them
    p.decision.evidence = vec![first.koid, first.decision];
    let err = k
        .publish_ontology(p)
        .expect_err("evidence the caller cannot read");
    // as for an id nothing was stored under: the refusal says nothing about acme
    assert!(matches!(err, KError::NotFound(_)), "{err}");
    let missing = KOID::from_hex("00000000271000000099000000c0ffee").unwrap();
    let mut p = Publication::direct(
        who("alice", &["editor"], "globex"),
        Some(theirs.koid),
        theirs.version,
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: Some("globex".into()),
            schema_version: 1,
            tags: vec![],
        },
        shop().to_property_map(),
    );
    p.decision.evidence = vec![missing];
    assert!(matches!(k.publish_ontology(p), Err(KError::NotFound(_))));
    // the same holds for a certification
    let cert = k.certify(Certification {
        context: who("bob", &["ontology-reviewer"], "acme").into(),
        ontology: first.koid,
        section: "classes".into(),
        element: "Order".into(),
        kind: CertificationKind::Certify,
        level: "gold".into(),
        rationale: None,
        evidence: vec![theirs.impact],
        valid_for_millis: 1_000,
    });
    assert!(matches!(cert, Err(KError::NotFound(_))), "{cert:?}");
}

/// A governance record names only its own scope's records: an author who reads every tenant
/// (an untenanted admin) cannot cite a tenant's record in a global decision or certification,
/// which everyone may read. A tenant's record may cite a shared, untenanted one.
#[test]
fn a_decision_cites_only_its_own_scopes_records() {
    let k = kernel();
    let (first, _, _) = acme(&k);
    let root = || Subject::with_roles("root", &["admin"]);
    let global = |evidence: Vec<KOID>| {
        let mut p = Publication::direct(
            root(),
            None,
            0,
            Metadata {
                type_name: ONTOLOGY_TYPE.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            shop().to_property_map(),
        );
        p.decision.evidence = evidence;
        p.security = Some(SecurityDescriptor {
            owner: "root".into(),
            acl: vec![AclEntry {
                principal: "*".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        });
        k.publish_ontology(p)
    };
    let refused = global(vec![first.decision]).expect_err("a tenant's record in a global decision");
    assert!(matches!(refused, KError::NotFound(_)), "{refused}");
    let shared = global(vec![]).unwrap();
    let cert = |ontology: KOID, who: Subject, evidence: Vec<KOID>| {
        k.certify(Certification {
            context: who.into(),
            ontology,
            section: "classes".into(),
            element: "Order".into(),
            kind: CertificationKind::Certify,
            level: "gold".into(),
            rationale: None,
            evidence,
            valid_for_millis: 1_000,
        })
    };
    let refused = cert(shared.koid, root(), vec![first.impact]).expect_err("cross-scope");
    assert!(matches!(refused, KError::NotFound(_)), "{refused}");
    // a tenant's certification may rest on a shared record
    cert(first.koid, root(), vec![shared.decision]).unwrap();
}
