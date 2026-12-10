//! Certification of ontology elements. Each certify, renew or revoke is a new record that never
//! changes; an element's certification is its newest record, read against the kernel clock and
//! the element as the current version defines it.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    Certification, CertificationKind, DecisionInput, Publication, Published, CERTIFICATION_TYPE,
    CERTIFIES,
};
use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
use aikoql_kernel::*;
use ontology_shop::*;
use std::sync::Arc;

const DAY: u64 = 86_400_000;

fn kernel() -> (Kernel, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0xC0FFEE).unwrap();
    (k, clock)
}

fn who(name: &str, roles: &[&str], tenant: Option<&str>) -> Subject {
    let s = Subject::with_roles(name, roles);
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

fn admin() -> Subject {
    who("admin", &["admin"], None)
}

fn reviewer() -> Subject {
    who("bob", &["ontology-reviewer"], None)
}

/// Publishes `def` as the next version of `koid`, readable by everyone in `tenant`.
fn publish(
    k: &Kernel,
    tenant: Option<&str>,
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
            tenant: tenant.map(String::from),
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
    })
    .expect("published")
}

fn act(
    k: &Kernel,
    s: Subject,
    ontology: KOID,
    element: (&str, &str),
    kind: CertificationKind,
) -> KResult<KOID> {
    k.certify(Certification {
        context: s.into(),
        ontology,
        section: element.0.into(),
        element: element.1.into(),
        kind,
        level: "gold".into(),
        rationale: Some("matches the finance definition".into()),
        evidence: vec![],
        valid_for_millis: 30 * DAY,
    })
    .map(|c| c.record)
}

fn state(k: &Kernel, ontology: KOID, element: (&str, &str)) -> String {
    k.certification(&admin(), &ontology, element.0, element.1)
        .unwrap()
        .state
}

fn refused<T: std::fmt::Debug>(r: KResult<T>, code: &str) {
    let e = r.expect_err(code).to_string();
    assert!(e.contains(code), "{code}: {e}");
}

fn records(k: &Kernel) -> Vec<KnowledgeObject> {
    k.scan_by_type(&admin(), CERTIFICATION_TYPE).unwrap()
}

const REVENUE: (&str, &str) = ("metrics", "revenue");

#[test]
fn certification_history_is_append_only() {
    let (k, clock) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    assert_eq!(state(&k, o.koid, REVENUE), "uncertified");

    let first = act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    let stored = k.get(admin(), &first).unwrap();
    assert_eq!(state(&k, o.koid, REVENUE), "certified");
    clock.tick(DAY);
    let renewed = act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Renew).unwrap();
    clock.tick(DAY);
    let revoked = act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Revoke).unwrap();
    assert_eq!(state(&k, o.koid, REVENUE), "revoked");

    let ids = [first, renewed, revoked];
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        3,
        "each act is its own record"
    );
    let all = records(&k);
    assert_eq!(all.len(), 3);
    for r in &all {
        assert_eq!(
            r.version, 1,
            "a certification record never gets a second version"
        );
        assert_eq!(
            r.properties.get("ontology"),
            Some(&Value::Text(o.koid.to_hex()))
        );
        assert_eq!(
            r.properties.get("section"),
            Some(&Value::Text("metrics".into()))
        );
        assert_eq!(
            r.properties.get("element"),
            Some(&Value::Text("revenue".into()))
        );
        assert_eq!(r.properties.get("actor"), Some(&Value::Text("bob".into())));
        assert_eq!(
            r.properties.get("ontology_version"),
            Some(&Value::Int(o.version as i64))
        );
    }
    let after = k.get(admin(), &first).unwrap();
    assert_eq!(
        (after.version, &after.properties),
        (stored.version, &stored.properties)
    );
    let kinds: Vec<_> = ids
        .iter()
        .map(|id| k.get(admin(), id).unwrap().properties.get("kind").cloned())
        .collect();
    assert_eq!(
        kinds,
        ["certify", "renew", "revoke"].map(|s| Some(Value::Text(s.into())))
    );
    // expiry is set from the kernel clock, never the request
    let r = k.get(admin(), &renewed).unwrap();
    assert_eq!(
        r.properties.get("expires_at"),
        Some(&Value::Int((10_000 + DAY + 30 * DAY) as i64))
    );
    let edges = k.inbound_edges(&o.koid, Some(CERTIFIES)).unwrap();
    assert_eq!(
        edges.len(),
        3,
        "every record names the ontology it certifies"
    );

    // the records themselves are never changed, forgotten or erased
    for id in ids {
        let head = k.get(admin(), &id).unwrap();
        let mut r = RememberRequest::update(admin(), id, head.metadata.clone());
        r.properties = head.properties.clone();
        r.properties
            .insert("level".into(), Value::Text("platinum".into()));
        r.expected_version = Some(head.version);
        refused(k.remember(r), "ONT-GOV-009");
        refused(
            k.forget(admin(), &id, ForgetMode::Tombstone, None, None),
            "ONT-GOV-009",
        );
        refused(
            k.forget(admin(), &id, ForgetMode::Erase, None, None),
            "ONT-GOV-009",
        );
    }
    let mut r = RememberRequest::create(
        admin(),
        Metadata {
            type_name: CERTIFICATION_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties = k.get(admin(), &first).unwrap().properties;
    refused(k.remember(r), "ONT-GOV-009");
}

#[test]
fn a_certification_expires_on_the_kernel_clock() {
    let (k, clock) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    clock.tick(30 * DAY - 1);
    assert_eq!(state(&k, o.koid, REVENUE), "certified");
    clock.tick(1);
    let status = k
        .certification(&admin(), &o.koid, "metrics", "revenue")
        .unwrap();
    assert_eq!(status.state, "expired");
    assert_eq!(status.diagnostics, vec!["ONT-GOV-006".to_string()]);
    // an expired certification is renewed, not certified again
    refused(
        act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify),
        "ONT-GOV-008",
    );
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Renew).unwrap();
    let status = k
        .certification(&admin(), &o.koid, "metrics", "revenue")
        .unwrap();
    assert_eq!(status.state, "certified");
    assert_eq!(status.expires_at, Some(10_000 + 60 * DAY));
    assert!(status.diagnostics.is_empty());
}

/// Certifying is a person's decision: an agent, or anyone without the reviewer role, is refused.
#[test]
fn only_a_qualified_person_certifies() {
    let (k, _) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    refused(
        act(
            &k,
            who("carol", &["editor"], None),
            o.koid,
            REVENUE,
            CertificationKind::Certify,
        ),
        "ONT-GOV-004",
    );
    refused(
        act(
            &k,
            who("bot", &["agent", "ontology-reviewer"], None),
            o.koid,
            REVENUE,
            CertificationKind::Certify,
        ),
        "ONT-GOV-007",
    );
    assert!(records(&k).is_empty());
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    for (s, code) in [
        (who("carol", &["editor"], None), "ONT-GOV-004"),
        (who("bot", &["agent", "admin"], None), "ONT-GOV-007"),
    ] {
        refused(act(&k, s, o.koid, REVENUE, CertificationKind::Revoke), code);
    }
    assert_eq!(records(&k).len(), 1);
}

/// Only an element of the current version is certified, and the acts follow in order.
#[test]
fn a_certification_names_an_element_that_exists() {
    let (k, _) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    for element in [
        ("metrics", "no_such_metric"),
        ("classes", "revenue"),
        ("no_such_section", "revenue"),
        ("metrics", ""),
    ] {
        refused(
            act(&k, reviewer(), o.koid, element, CertificationKind::Certify),
            "ONT-GOV-008",
        );
    }
    // the target must be an ontology, not one of its records
    refused(
        act(
            &k,
            reviewer(),
            o.impact,
            REVENUE,
            CertificationKind::Certify,
        ),
        "ONT-GOV-008",
    );
    // nothing to renew or revoke yet
    for kind in [CertificationKind::Renew, CertificationKind::Revoke] {
        refused(act(&k, reviewer(), o.koid, REVENUE, kind), "ONT-GOV-008");
    }
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    // certified already: renew it instead
    refused(
        act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify),
        "ONT-GOV-008",
    );
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Revoke).unwrap();
    refused(
        act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Revoke),
        "ONT-GOV-008",
    );
    refused(
        act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Renew),
        "ONT-GOV-008",
    );
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    assert_eq!(records(&k).len(), 3);
}

/// A certification vouches for the element as it was: a version that changes or removes it leaves
/// the certification stale until it is renewed; a version that leaves it alone keeps it.
#[test]
fn a_changed_element_needs_renewal() {
    let (k, _) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();

    let mut other = shop();
    class(&mut other, "Invoice", &[]);
    let v2 = publish(&k, None, Some(o.koid), o.version, &other);
    assert_eq!(state(&k, o.koid, REVENUE), "certified", "revenue untouched");
    let invoice = ("classes", "Invoice");
    act(&k, reviewer(), o.koid, invoice, CertificationKind::Certify).unwrap();

    let mut changed = other.clone();
    changed
        .metrics
        .iter_mut()
        .find(|m| m.id == "revenue")
        .unwrap()
        .description = Some("revenue net of refunds".into());
    let v3 = publish(&k, None, Some(o.koid), v2.version, &changed);
    let status = k
        .certification(&admin(), &o.koid, "metrics", "revenue")
        .unwrap();
    assert_eq!(status.state, "stale");
    assert_eq!(status.ontology_version, Some(o.version));
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Renew).unwrap();
    let status = k
        .certification(&admin(), &o.koid, "metrics", "revenue")
        .unwrap();
    assert_eq!(status.state, "certified");
    assert_eq!(status.ontology_version, Some(v3.version));

    assert_eq!(state(&k, o.koid, invoice), "certified");
    let mut removed = changed.clone();
    removed.classes.remove("Invoice");
    publish(&k, None, Some(o.koid), v3.version, &removed);
    assert_eq!(state(&k, o.koid, invoice), "stale");
}

/// Certifications live in the ontology's tenant: another tenant neither reads nor writes them.
#[test]
fn a_certification_stays_in_its_tenant() {
    let (k, _) = kernel();
    let o = publish(&k, Some("acme"), None, 0, &shop());
    let acme = who("bob", &["ontology-reviewer"], Some("acme"));
    let globex = who("eve", &["ontology-reviewer"], Some("globex"));
    let record = act(
        &k,
        acme.clone(),
        o.koid,
        REVENUE,
        CertificationKind::Certify,
    )
    .unwrap();
    let ko = k.get(acme.clone(), &record).unwrap();
    assert_eq!(ko.metadata.tenant.as_deref(), Some("acme"));
    assert!(
        k.get(globex.clone(), &record).is_err(),
        "another tenant read it"
    );
    assert!(
        k.certification(&globex, &o.koid, "metrics", "revenue")
            .is_err(),
        "another tenant read the status"
    );
    assert!(act(&k, globex, o.koid, REVENUE, CertificationKind::Revoke).is_err());
    assert_eq!(
        k.certification(&acme, &o.koid, "metrics", "revenue")
            .unwrap()
            .state,
        "certified"
    );
}

/// A seeded run of acts, clock ticks and publications against a model: the state always matches
/// the model, every accepted act adds exactly one record, and no record ever changes.
#[test]
fn certification_matches_a_model_under_random_acts() {
    let (k, clock) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    let mut head = o.version;
    let mut def = shop();
    let mut seed = 0x0c3e_7f1a_u64;
    let mut next = |n: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % n
    };
    // model: None = uncertified; Some((revoked, expires_at, changed_since))
    let mut model: Option<(bool, u64, bool)> = None;
    let mut seen: Vec<(KOID, PropertyMap)> = vec![];
    let mut now = 10_000u64;
    for round in 0..300 {
        let expected = match model {
            None => "uncertified",
            Some((true, _, _)) => "revoked",
            Some((false, _, true)) => "stale",
            Some((false, exp, false)) if now >= exp => "expired",
            Some(_) => "certified",
        };
        assert_eq!(state(&k, o.koid, REVENUE), expected, "round {round}");
        match next(5) {
            0 => {
                let d = next(40 * DAY);
                clock.tick(d);
                now += d;
            }
            1 => {
                // a new version that changes revenue's description, or leaves it alone
                let touch = next(2) == 0;
                if touch {
                    let m = def.metrics.iter_mut().find(|m| m.id == "revenue").unwrap();
                    m.description = Some(format!("round {round}"));
                } else {
                    class(&mut def, &format!("C{round}"), &[]);
                }
                head = publish(&k, None, Some(o.koid), head, &def).version;
                if touch {
                    if let Some(m) = model.as_mut() {
                        m.2 = true;
                    }
                }
            }
            n => {
                let kind = [
                    CertificationKind::Certify,
                    CertificationKind::Renew,
                    CertificationKind::Revoke,
                ][(n - 2) as usize];
                let live = matches!(model, Some((false, _, _)));
                let ok = match kind {
                    CertificationKind::Certify => {
                        !matches!(expected, "certified" | "expired" | "stale")
                    }
                    _ => live,
                };
                let r = act(&k, reviewer(), o.koid, REVENUE, kind);
                assert_eq!(
                    r.is_ok(),
                    ok,
                    "round {round}: {kind:?} from {expected}: {r:?}"
                );
                if let Ok(id) = r {
                    seen.push((id, k.get(admin(), &id).unwrap().properties));
                    model = match kind {
                        CertificationKind::Revoke => Some((true, 0, false)),
                        _ => Some((false, now + 30 * DAY, false)),
                    };
                } else {
                    refused(r, "ONT-GOV-008");
                }
            }
        }
    }
    assert!(
        seen.len() > 20,
        "the run exercised the acts: {}",
        seen.len()
    );
    assert_eq!(records(&k).len(), seen.len());
    for (id, props) in &seen {
        let ko = k.get(admin(), id).unwrap();
        assert_eq!((ko.version, &ko.properties), (1, props));
    }
}

/// Certification is recorded by a reviewer, never claimed in a definition: a publication that
/// sets an element's certification text stores the element without it, and a certification
/// already recorded is unaffected.
#[test]
fn a_definition_cannot_claim_certification() {
    let (k, _) = kernel();
    let mut claimed = shop();
    for m in &mut claimed.metrics {
        m.certification = Some("gold".into());
    }
    let o = publish(&k, None, None, 0, &claimed);
    let head =
        OntologyDef::from_property_map(&k.get(admin(), &o.koid).unwrap().properties).unwrap();
    assert!(
        head.metrics.iter().all(|m| m.certification.is_none()),
        "a claimed certification was stored"
    );
    assert_eq!(state(&k, o.koid, REVENUE), "uncertified");
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    let again = publish(&k, None, Some(o.koid), o.version, &claimed);
    assert_eq!(
        again.semantic_version, "1.0.0",
        "a stripped claim is no change"
    );
    assert_eq!(state(&k, o.koid, REVENUE), "certified");
}

/// A certification holds for the element's content: each change below leaves it stale, and it
/// holds again only for the very content it certified (a rollback or a reintroduction of the
/// same definition), never for other content under the same id.
#[test]
fn a_certification_holds_only_for_the_content_it_certified() {
    let (k, _) = kernel();
    let o = publish(&k, None, None, 0, &shop());
    act(&k, reviewer(), o.koid, REVENUE, CertificationKind::Certify).unwrap();
    let revenue = |d: &mut OntologyDef| -> MetricDef {
        d.metrics
            .iter()
            .find(|m| m.id == "revenue")
            .unwrap()
            .clone()
    };
    let with = |f: &dyn Fn(&mut MetricDef)| {
        let mut d = shop();
        let m = d.metrics.iter_mut().find(|m| m.id == "revenue").unwrap();
        f(m);
        d
    };
    let renamed = {
        let mut d = shop();
        let mut m = revenue(&mut d);
        d.metrics.retain(|m| m.id != "revenue" && m.id != "aov");
        d.terms
            .retain(|t| t.refers_to != SemanticRef::Metric("revenue".into()));
        m.id = "net_revenue".into();
        d.metrics.push(m);
        d
    };
    let removed = {
        let mut d = shop();
        d.metrics.retain(|m| m.id != "revenue" && m.id != "aov");
        d.terms
            .retain(|t| t.refers_to != SemanticRef::Metric("revenue".into()));
        d
    };
    let cases: Vec<(&str, OntologyDef, &str)> = vec![
        (
            "an alias added",
            with(&|m| {
                m.aliases.push(TermAlias {
                    text: "turnover".into(),
                    locale: None,
                    preferred: false,
                    source: None,
                })
            }),
            "stale",
        ),
        (
            "the description changed",
            with(&|m| m.description = Some("net of refunds".into())),
            "stale",
        ),
        (
            "the unit changed",
            with(&|m| m.unit = Some("EUR".into())),
            "stale",
        ),
        ("renamed", renamed, "stale"),
        ("removed", removed, "stale"),
        // the same content again, as a rollback or a reintroduction publishes it
        ("the certified content back", shop(), "certified"),
        (
            "reintroduced under the same id with other content",
            with(&|m| m.description = Some("gross, before refunds".into())),
            "stale",
        ),
    ];
    let mut version = o.version;
    for (what, def, want) in cases {
        version = publish(&k, None, Some(o.koid), version, &def).version;
        assert_eq!(state(&k, o.koid, REVENUE), want, "{what}");
    }
}
