//! Ontology versions are written only by publication, which stores the version, its impact report
//! and the decision behind it together. The server sets the semantic version and everything the
//! impact report says about the change; no other write of these records is accepted.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::{
    DecisionInput, Publication, Published, CERTIFICATION_TYPE, DECISION_TYPE, IMPACT_TYPE,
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

fn ctx() -> KnowledgeContext {
    KnowledgeContext::new(Subject::with_roles("alice", &["admin"]))
}

fn meta(ty: &str) -> Metadata {
    Metadata {
        type_name: ty.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

fn decision() -> DecisionInput {
    DecisionInput {
        kind: "publish".into(),
        policy: "direct".into(),
        policy_version: 1,
        rationale: Some("first cut".into()),
        evidence: vec![],
        evidence_versions: Default::default(),
        expected_policy_generation: None,
        proposal: None,
    }
}

fn publication(koid: Option<KOID>, expected: u64, def: &OntologyDef) -> Publication {
    Publication {
        context: ctx(),
        koid,
        expected_version: expected,
        metadata: meta(ONTOLOGY_TYPE),
        properties: def.to_property_map(),
        security: None,
        note: None,
        decision: decision(),
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    }
}

fn publish(k: &Kernel, koid: Option<KOID>, expected: u64, def: &OntologyDef) -> Published {
    k.publish_ontology(publication(koid, expected, def))
        .expect("published")
}

fn text(ko: &KnowledgeObject, key: &str) -> String {
    match ko.properties.get(key) {
        Some(Value::Text(t)) => t.clone(),
        other => panic!("{key}: {other:?}"),
    }
}

fn int(ko: &KnowledgeObject, key: &str) -> i64 {
    match ko.properties.get(key) {
        Some(Value::Int(i)) => *i,
        other => panic!("{key}: {other:?}"),
    }
}

fn get(k: &Kernel, koid: &KOID) -> KnowledgeObject {
    k.get(ctx(), koid).expect("stored")
}

fn refused<T: std::fmt::Debug>(what: &str, r: KResult<T>) {
    let msg = r.expect_err(what).to_string();
    assert!(msg.contains("ONT-GOV-009"), "{what}: {msg}");
}

#[test]
fn a_plain_write_of_a_governed_record_is_refused() {
    let k = kernel();
    for ty in [
        ONTOLOGY_TYPE,
        IMPACT_TYPE,
        DECISION_TYPE,
        CERTIFICATION_TYPE,
    ] {
        let mut r = RememberRequest::create(ctx(), meta(ty));
        r.properties = shop().to_property_map();
        refused(&format!("remember {ty}"), k.remember(r.clone()));
        refused(
            &format!("transact {ty}"),
            k.transact(vec![TransactionOp::new(ctx(), r)]),
        );
    }
    let p = publish(&k, None, 0, &shop());
    let mut r = RememberRequest::update(ctx(), p.koid, meta(ONTOLOGY_TYPE));
    r.properties = shop().to_property_map();
    r.expected_version = Some(p.version);
    refused("remember over a published ontology", k.remember(r));
    for koid in [p.koid, p.impact, p.decision] {
        let head = get(&k, &koid);
        let mut r = RememberRequest::update(ctx(), koid, head.metadata.clone());
        r.properties = head.properties.clone();
        r.expected_version = Some(head.version);
        // turning a governed record into a plain one is a write of it too
        r.metadata.type_name = "Note".into();
        refused("retype a governed record", k.remember(r));
    }
}

#[test]
fn a_governed_record_is_never_forgotten_or_moved_through_its_lifecycle() {
    let k = kernel();
    let p = publish(&k, None, 0, &shop());
    for koid in [p.koid, p.impact, p.decision] {
        refused(
            "tombstone",
            k.forget(ctx(), &koid, ForgetMode::Tombstone, None, None),
        );
        refused(
            "erase",
            k.forget(ctx(), &koid, ForgetMode::Erase, None, None),
        );
        let erased = k.erase_many(ctx(), &[koid]);
        refused("erase_many", erased.into_iter().next().unwrap().1);
        refused(
            "evolve",
            k.evolve(
                ctx(),
                &koid,
                LifecycleState::Active,
                Origin::System,
                None,
                None,
            ),
        );
        assert!(k.get(ctx(), &koid).is_ok(), "still stored");
    }
}

/// The server owns the semantic version: whatever the caller sends is replaced by the version the
/// change itself calls for.
#[test]
fn the_server_sets_the_semantic_version() {
    let k = kernel();
    let mut claimed = shop().to_property_map();
    claimed.insert("semantic_version".into(), Value::Text("9.9.9".into()));
    let mut p = publication(None, 0, &shop());
    p.properties = claimed;
    let first = k.publish_ontology(p).unwrap();
    assert_eq!(first.semantic_version, "1.0.0");
    assert_eq!(text(&get(&k, &first.koid), "semantic_version"), "1.0.0");

    let mut added = shop();
    class(&mut added, "Invoice", &[]);
    let minor = publish(&k, Some(first.koid), first.version, &added);
    assert_eq!(minor.semantic_version, "1.1.0");
    let mut doc = added.clone();
    doc.classes.get_mut("Invoice").unwrap().description = Some("Bills".into());
    let patch = publish(&k, Some(first.koid), minor.version, &doc);
    assert_eq!(patch.semantic_version, "1.1.1");
    let major = publish(&k, Some(first.koid), patch.version, &shop());
    assert_eq!(major.semantic_version, "2.0.0");
    let same = publish(&k, Some(first.koid), major.version, &shop());
    assert_eq!(same.semantic_version, "2.0.0", "no change, no new number");
    assert_eq!(same.version, major.version + 1, "still a new version");
}

/// The impact report describes exactly the version it was written with, and the kernel, not the
/// caller, says what changed.
#[test]
fn the_impact_report_names_the_version_it_describes() {
    let k = kernel();
    let mut with_invoice = shop();
    class(&mut with_invoice, "Invoice", &[]);
    let first = publish(&k, None, 0, &with_invoice);
    let impact = get(&k, &first.impact);
    assert_eq!(impact.metadata.type_name, IMPACT_TYPE);
    assert_eq!(text(&impact, "ontology"), first.koid.to_hex());
    assert_eq!(int(&impact, "ontology_version"), first.version as i64);
    assert_eq!(int(&impact, "previous_version"), 0);
    assert_eq!(text(&impact, "semantic_version"), "1.0.0");

    let next = publish(&k, Some(first.koid), first.version, &shop());
    let impact = get(&k, &next.impact);
    assert_eq!(int(&impact, "previous_version"), first.version as i64);
    assert_eq!(text(&impact, "previous_semantic_version"), "1.0.0");
    assert_eq!(text(&impact, "level"), "major");
    let Some(Value::List(changes)) = impact.properties.get("changes") else {
        panic!("changes")
    };
    assert_eq!(changes.len(), 1, "{changes:?}");
    let Value::Map(c) = &changes[0] else {
        panic!("a change")
    };
    assert_eq!(c.get("section"), Some(&Value::Text("classes".into())));
    assert_eq!(c.get("element"), Some(&Value::Text("Invoice".into())));
    assert_eq!(c.get("kind"), Some(&Value::Text("removed".into())));
    let Some(Value::List(codes)) = impact.properties.get("diagnostics") else {
        panic!("diagnostics")
    };
    assert!(
        codes.contains(&Value::Text("ONT-COMPAT-001".into())),
        "{codes:?}"
    );
}

/// The decision names who decided (from the session, never the request), the policy, the evidence
/// and the version it published.
#[test]
fn the_decision_names_its_actor_policy_and_version() {
    let k = kernel();
    let first = publish(&k, None, 0, &shop());
    let mut p = publication(Some(first.koid), first.version, &shop());
    p.decision.evidence = vec![first.impact];
    p.decision.rationale = Some("re-check".into());
    let second = k.publish_ontology(p).unwrap();
    let d = get(&k, &second.decision);
    assert_eq!(d.metadata.type_name, DECISION_TYPE);
    assert_eq!(text(&d, "actor"), "alice");
    assert_eq!(text(&d, "kind"), "publish");
    assert_eq!(text(&d, "policy"), "direct");
    assert_eq!(int(&d, "policy_version"), 1);
    assert_eq!(text(&d, "rationale"), "re-check");
    assert_eq!(text(&d, "target"), first.koid.to_hex());
    assert_eq!(int(&d, "target_version"), second.version as i64);
    assert_eq!(
        d.properties.get("evidence"),
        Some(&Value::List(vec![Value::Text(first.impact.to_hex())]))
    );
    assert_eq!(
        text(&d, "evidence_digest").len(),
        64,
        "a sha-256 hex digest"
    );
}

/// A publication must name the head it read: a stale or missing expected version is refused and
/// writes none of the three records.
#[test]
fn a_stale_publication_writes_nothing() {
    let k = kernel();
    let first = publish(&k, None, 0, &shop());
    let _second = publish(&k, Some(first.koid), first.version, &shop());
    let before = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), IMPACT_TYPE)
        .unwrap()
        .len();
    let err = k
        .publish_ontology(publication(Some(first.koid), first.version, &shop()))
        .expect_err("stale");
    assert!(matches!(err, KError::VersionConflict { .. }), "{err}");
    let err = k
        .publish_ontology(publication(Some(first.koid), 0, &shop()))
        .expect_err("an update must name its head");
    assert!(matches!(err, KError::VersionConflict { .. }), "{err}");
    let after = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), IMPACT_TYPE)
        .unwrap()
        .len();
    assert_eq!(
        before, after,
        "a refused publication wrote an impact report"
    );
}

/// The write gate still applies to a publication: an ontology that does not validate is refused,
/// and with it the impact report and the decision.
#[test]
fn a_publication_that_does_not_validate_writes_nothing() {
    let k = kernel();
    let mut bad = shop();
    bad.metrics[0].grain = vec![];
    let err = k
        .publish_ontology(publication(None, 0, &bad))
        .expect_err("refused");
    assert!(err.to_string().contains("ONT-METRIC-003"), "{err}");
    let subj = Subject::with_roles("alice", &["admin"]);
    for ty in [ONTOLOGY_TYPE, IMPACT_TYPE, DECISION_TYPE] {
        assert!(
            k.scan_by_type(&subj, ty).unwrap().is_empty(),
            "{ty} written"
        );
    }
}

/// A publication's records live in its tenant: another tenant reads none of them.
#[test]
fn a_publication_stays_in_its_tenant() {
    let k = kernel();
    let mut p = publication(None, 0, &shop());
    p.context = KnowledgeContext::new(Subject::with_roles("alice", &["editor"]).in_tenant("acme"));
    p.metadata.tenant = Some("acme".into());
    let out = k.publish_ontology(p).unwrap();
    let other = KnowledgeContext::new(Subject::with_roles("bob", &["editor"]).in_tenant("globex"));
    for koid in [out.koid, out.impact, out.decision] {
        let seen = k.get(other.clone(), &koid);
        assert!(seen.is_err(), "another tenant read {koid:?}");
    }
    let same = KnowledgeContext::new(Subject::with_roles("alice", &["editor"]).in_tenant("acme"));
    for koid in [out.impact, out.decision] {
        let ko = k.get(same.clone(), &koid).expect("the tenant reads it");
        assert_eq!(ko.metadata.tenant.as_deref(), Some("acme"));
    }
}

/// Every other write path refuses a governed record the same way: neither one made of that
/// type, nor one that replaces, splits, invalidates or verifies a published one. A merge or a
/// contradiction that reads one writes a new, ordinary record that names it: the governed record
/// is left as it was.
#[test]
fn no_other_write_path_makes_or_changes_a_governed_record() {
    let k = kernel();
    let p = publish(&k, None, 0, &shop());
    let ev = || {
        vec![Evidence::new(
            "doc/governed.md",
            EvidenceMethod::HumanProvided,
        )]
    };
    let new_note = || {
        k.remember(RememberRequest::create(ctx(), meta("Note")))
            .unwrap()
            .koid
    };
    let (note, other) = (new_note(), new_note());
    let before: Vec<KnowledgeObject> = [p.koid, p.impact, p.decision]
        .iter()
        .map(|id| get(&k, id))
        .collect();
    for ty in [
        ONTOLOGY_TYPE,
        IMPACT_TYPE,
        DECISION_TYPE,
        CERTIFICATION_TYPE,
    ] {
        let props = shop().to_property_map();
        let mut o = ObservationRequest::new(ctx(), ty);
        o.properties = props.clone();
        o.evidence = ev();
        refused(&format!("observe {ty}"), k.observe(o));
        let mut i = IngestRequest::new(ctx(), ty);
        i.properties = props.clone();
        i.evidence = ev();
        refused(&format!("ingest {ty}"), k.ingest_observation(i));
        let mut a = AssertionRequest::new(ctx(), ty);
        a.properties = props.clone();
        a.evidence = ev();
        a.authority = Some("source_code".into());
        refused(&format!("assert {ty}"), k.assert_knowledge(a));
        let mut s = SupersedeRequest::new(ctx(), note, ty);
        s.properties = props.clone();
        s.evidence = ev();
        refused(&format!("supersede a note with {ty}"), k.supersede(s));
        let mut m = MergeRequest::new(ctx(), ty, vec![note, other]);
        m.properties = Some(props.clone());
        m.evidence = ev();
        refused(&format!("merge into {ty}"), k.merge(m));
    }
    for koid in [p.koid, p.impact, p.decision] {
        let mut s = SupersedeRequest::new(ctx(), koid, "Note");
        s.evidence = ev();
        refused("supersede a governed record", k.supersede(s));
        let mut m = MergeRequest::new(ctx(), "Note", vec![koid, note]);
        m.properties = Some(PropertyMap::new());
        m.evidence = ev();
        let merged = k.merge(m).expect("a merge reading a governed record").koid;
        assert_eq!(get(&k, &merged).metadata.type_name, "Note");
        // an ontology's halves fail validation before anything else; an impact report's or a
        // decision's do not, so there only governance can refuse the split
        let mut sp = SplitRequest::new(ctx(), koid);
        sp.reason = "two things".into();
        let props = get(&k, &koid).properties;
        let key = props.keys().next().unwrap().clone();
        sp.b_properties.insert(key.clone(), props[&key].clone());
        let split = k.split(sp).map(|_| ());
        if koid == p.koid {
            assert!(split.is_err(), "split an ontology");
        } else {
            refused("split a governed record", split);
        }
        let mut inv = InvalidationRequest::new(ctx(), koid);
        inv.evidence = ev();
        refused("invalidate a governed record", k.invalidate(inv));
        let mut v = VerificationRequest::new(ctx(), koid);
        v.evidence = ev();
        refused("verify a governed record", k.verify_knowledge(v));
        let mut c = ContradictionRequest::new(ctx(), koid);
        c.evidence = ev();
        c.authority = Some("source_code".into());
        c.counter_props
            .insert("disputes".into(), Value::Text("this record".into()));
        k.contradict(c)
            .expect("a claim against a governed record is its own record");
    }
    for b in before {
        assert_eq!(get(&k, &b.koid), b, "left as it was");
    }
}
