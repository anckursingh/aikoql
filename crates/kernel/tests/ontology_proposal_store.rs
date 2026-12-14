//! What the kernel lets be stored as a proposal, a piece of evidence or a discovery run: a record
//! that decodes, under the one id its content names. Anything else is refused on every write
//! path, by code, without echoing what was stored.

use aikoql_kernel::knowledge::proposal::{
    run_id, EvidenceDef, ProposalDef, ProposalKind, RunDef, SourceRef, EVIDENCES, EVIDENCE_TYPE,
    PROPOSAL_TYPE, RUN_TYPE,
};
use aikoql_kernel::*;
use std::collections::BTreeMap;
use std::sync::Arc;

const CANARY: &str = "canary-5d21-stored-text";

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap()
}

fn ctx(tenant: Option<&str>) -> KnowledgeContext {
    let s = Subject::with_roles("alice", &["admin"]);
    KnowledgeContext::new(match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    })
}

fn meta(type_name: &str, tenant: Option<&str>) -> Metadata {
    Metadata {
        type_name: type_name.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: vec![],
    }
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn source(name: &str, snapshot: &str) -> SourceRef {
    SourceRef {
        source: name.into(),
        snapshot: Some(snapshot.into()),
        ..Default::default()
    }
}

fn a_run() -> RunDef {
    RunDef {
        sources: vec![source("crm", "fp-1"), source("shop", "fp-2")],
        policies: vec!["suggest_identities/1".into(), "suggest_links/1".into()],
        created_at: 1_000,
        proposal_count: 1,
        evidence_count: 1,
        ..Default::default()
    }
}

fn a_proposal(run: KOID) -> ProposalDef {
    ProposalDef {
        namespace: "sources".into(),
        kind: ProposalKind::Identity,
        candidate: Value::Map(BTreeMap::from([
            ("container".to_string(), t("crm.customers")),
            ("note".to_string(), t(CANARY)),
        ])),
        method: "suggest_identities".into(),
        method_version: "1".into(),
        policy_version: "suggest_identities/1".into(),
        score: Some(0.9),
        created_at: 1_000,
        run,
        ..Default::default()
    }
}

fn an_evidence() -> EvidenceDef {
    EvidenceDef {
        subject: "crm.customers".into(),
        method: "suggest_identities".into(),
        method_version: "1".into(),
        observed_at: 1_000,
        summary: BTreeMap::from([("reason".to_string(), t(CANARY))]),
        ..Default::default()
    }
}

/// (type, properties, the id its content names) for one record of each reserved type.
fn records(tenant: Option<&str>) -> Vec<(&'static str, PropertyMap, KOID)> {
    let run = a_run();
    let p = a_proposal(run.id(tenant));
    let e = an_evidence();
    vec![
        (PROPOSAL_TYPE, p.to_property_map(), p.id(tenant).unwrap()),
        (EVIDENCE_TYPE, e.to_property_map(), e.id(tenant).unwrap()),
        (RUN_TYPE, run.to_property_map(), run.id(tenant)),
    ]
}

fn create(
    ty: &str,
    tenant: Option<&str>,
    koid: Option<KOID>,
    props: PropertyMap,
) -> RememberRequest {
    let mut r = RememberRequest::create(ctx(tenant), meta(ty, tenant));
    r.koid = koid;
    r.properties = props;
    r
}

/// A write through the path discovery uses, the only one allowed to store these records.
fn write(k: &Kernel, r: RememberRequest) -> KResult<Remembered> {
    let ctx = r.context.clone();
    k.transact_records(vec![TransactionOp::new(ctx, r)])
        .map(|mut v| v.remove(0))
}

fn refused_with(res: KResult<impl std::fmt::Debug>, code: &str) {
    let e = res.expect_err("the write was accepted").to_string();
    assert!(e.contains(code), "{code}: {e}");
    assert!(!e.contains(CANARY), "the refusal echoes stored text: {e}");
    // it names what was refused: a record, never an ontology
    assert!(e.contains(") record") && !e.contains("ontology"), "{e}");
}

#[test]
fn a_record_is_stored_only_under_the_id_of_its_content() {
    for tenant in [None, Some("acme")] {
        let other = if tenant.is_some() { None } else { Some("acme") };
        let foreign = records(other);
        for ((ty, props, id), (_, _, foreign_id)) in records(tenant).into_iter().zip(foreign) {
            let k = kernel();
            let wrong = KOID([0xAB; 16]);
            for koid in [Some(wrong), None, Some(foreign_id)] {
                let r = create(ty, tenant, koid, props.clone());
                refused_with(write(&k, r), "ONT-STRUCT-002");
            }
            // the same refusal inside a batch takes the whole batch down
            let mut ok = RememberRequest::create(ctx(tenant), meta("note", tenant));
            ok.properties.insert("n".into(), Value::Int(1));
            let bad = create(ty, tenant, Some(wrong), props.clone());
            let ops = vec![
                TransactionOp::new(ctx(tenant), ok),
                TransactionOp::new(ctx(tenant), bad),
            ];
            refused_with(k.transact_records(ops), "ONT-STRUCT-002");
            let notes = k
                .scan_by_type(&Subject::with_roles("alice", &["admin"]), "note")
                .unwrap();
            assert!(notes.is_empty(), "{ty}: half a refused batch landed");

            let stored = write(&k, create(ty, tenant, Some(id), props)).unwrap();
            assert_eq!(stored.koid, id, "{ty} {tenant:?}");
        }
    }
}

#[test]
fn a_record_that_does_not_decode_is_refused_by_code() {
    let k = kernel();
    for (ty, mut props, _) in records(None) {
        // a required field of each type, made the wrong shape
        let key = match ty {
            PROPOSAL_TYPE => "kind",
            EVIDENCE_TYPE => "subject",
            _ => "policies",
        };
        props.insert(key.into(), Value::Int(7));
        props.insert("note".into(), t(CANARY));
        let r = create(ty, None, Some(KOID([1; 16])), props);
        refused_with(write(&k, r), "ONT-STRUCT-001");
    }
}

#[test]
fn a_newer_record_schema_is_refused() {
    let k = kernel();
    for (ty, mut props, id) in records(None) {
        props.insert("schema_version".into(), Value::Int(2));
        refused_with(
            write(&k, create(ty, None, Some(id), props)),
            "ONT-CODEC-001",
        );
    }
}

#[test]
fn an_update_must_keep_naming_the_same_record() {
    let k = kernel();
    let run = a_run();
    let p = a_proposal(run.id(None));
    let id = p.id(None).unwrap();
    write(
        &k,
        create(PROPOSAL_TYPE, None, Some(id), p.to_property_map()),
    )
    .unwrap();

    // more evidence for the same proposal is the same record
    let mut more = p.clone();
    more.evidence_refs = vec![KOID([3; 16])];
    let mut r = RememberRequest::update(ctx(None), id, meta(PROPOSAL_TYPE, None));
    r.properties = more.to_property_map();
    assert_eq!(write(&k, r).unwrap().version, 2);

    // another candidate is another proposal: it can't take this one's place
    let mut other = p;
    other.candidate = Value::Map(BTreeMap::from([("container".to_string(), t("crm.orders"))]));
    let mut r = RememberRequest::update(ctx(None), id, meta(PROPOSAL_TYPE, None));
    r.properties = other.to_property_map();
    refused_with(write(&k, r), "ONT-STRUCT-002");
}

#[test]
fn a_run_is_named_by_its_sources_and_policies_in_any_order() {
    let run = a_run();
    let id = run.id(None);
    assert_eq!(id, run_id(None, &run.sources, &run.policies));

    let mut reordered = run.clone();
    reordered.sources.reverse();
    reordered.policies.reverse();
    reordered.created_at = 9_999;
    reordered.proposal_count = 40;
    reordered.evidence_count = 70;
    assert_eq!(
        reordered.id(None),
        id,
        "order, time and counts don't name a run"
    );

    assert_ne!(run.id(Some("acme")), id, "a tenant's run is its own");
    let mut changed = run.clone();
    changed.sources[0].snapshot = Some("fp-3".into());
    assert_ne!(changed.id(None), id, "another snapshot is another run");
    let mut changed = run.clone();
    changed.policies[0] = "suggest_identities/2".into();
    assert_ne!(changed.id(None), id, "another policy is another run");

    let back = RunDef::from_property_map(&run.to_property_map()).unwrap();
    assert_eq!(back, run);
}

#[test]
fn a_record_a_newer_server_stored_is_not_overwritten() {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let newer = Kernel::open(store.clone(), clock.clone(), 0xC0FFEE)
        .unwrap()
        .with_known_record_schema(2);
    let mut stored = Vec::new();
    for (ty, mut props, id) in records(None) {
        props.insert("schema_version".into(), Value::Int(2));
        write(&newer, create(ty, None, Some(id), props.clone())).unwrap();
        stored.push((ty, props, id));
    }
    drop(newer);

    let k = Kernel::open(store, clock, 0xC0FFEE).unwrap();
    for (ty, props, id) in stored {
        // the same content again loses nothing
        let mut same = RememberRequest::update(ctx(None), id, meta(ty, None));
        same.properties = props.clone();
        write(&k, same).unwrap();
        // anything else would drop what the newer server meant
        let mut older = props;
        older.remove("schema_version");
        let mut r = RememberRequest::update(ctx(None), id, meta(ty, None));
        r.properties = older;
        refused_with(write(&k, r), "ONT-CODEC-001");
    }
}

fn edge(rel: &str, target: KOID, direction: Direction) -> RelationshipRef {
    RelationshipRef {
        rel_type: rel.into(),
        target,
        direction,
    }
}

/// Only discovery's own write path stores these records or the edges between them. Every other
/// write is refused by code, whichever path it takes, and leaves the store as it was.
#[test]
fn only_discovery_writes_records() {
    let k = kernel();
    let mine = records(None);
    let (_, p_props, p_id) = mine[0].clone();
    let (_, e_props, e_id) = mine[1].clone();
    write(&k, create(EVIDENCE_TYPE, None, Some(e_id), e_props)).unwrap();
    let mut first = create(PROPOSAL_TYPE, None, Some(p_id), p_props.clone());
    first.relationships = vec![edge(EVIDENCES, e_id, Direction::Inbound)];
    write(&k, first).unwrap();
    let mut note = RememberRequest::create(ctx(None), meta("note", None));
    note.properties.insert("n".into(), Value::Int(1));
    let note = k.remember(note).unwrap().koid;
    let mut twin = a_proposal(a_run().id(None));
    twin.candidate = Value::Map(BTreeMap::from([(
        "container".to_string(),
        t("crm.clients"),
    )]));
    let twin_id = twin.id(None).unwrap();
    write(
        &k,
        create(PROPOSAL_TYPE, None, Some(twin_id), twin.to_property_map()),
    )
    .unwrap();

    let update = |ty: &str, props: &PropertyMap| {
        let mut r = RememberRequest::update(ctx(None), p_id, meta(ty, None));
        r.properties = props.clone();
        r
    };
    let mut changed = p_props.clone();
    changed.insert("warnings".into(), Value::List(vec![t("ONT-GOV-001")]));
    let mut extra_edge = update(PROPOSAL_TYPE, &p_props);
    extra_edge.relationships = vec![
        edge(EVIDENCES, e_id, Direction::Inbound),
        edge("RELATED", note, Direction::Outbound),
    ];
    let forged_edge = |direction| {
        let mut r = RememberRequest::update(ctx(None), note, meta("note", None));
        r.properties.insert("n".into(), Value::Int(2));
        r.relationships = vec![edge(EVIDENCES, p_id, direction)];
        r
    };
    let mut fresh = records(Some("acme"));
    let (ty, props, id) = fresh.remove(0);

    let attempts: Vec<(&str, KResult<()>)> = vec![
        ("remember create", {
            let mut r = create(ty, Some("acme"), Some(id), props.clone());
            r.context = ctx(Some("acme"));
            k.remember(r).map(drop)
        }),
        (
            "remember update",
            k.remember(update(PROPOSAL_TYPE, &changed)).map(drop),
        ),
        (
            "retype to note",
            k.remember(update("note", &p_props)).map(drop),
        ),
        ("add an edge", k.remember(extra_edge).map(drop)),
        (
            "forged edge out",
            k.remember(forged_edge(Direction::Outbound)).map(drop),
        ),
        (
            "forged edge in",
            k.remember(forged_edge(Direction::Inbound)).map(drop),
        ),
        ("transact", {
            let r = update(PROPOSAL_TYPE, &changed);
            k.transact(vec![TransactionOp::new(ctx(None), r)]).map(drop)
        }),
        ("staged txn", {
            let mut tx = k
                .begin_transaction(Subject::with_roles("alice", &["admin"]), "t1")
                .unwrap();
            tx.stage(update(PROPOSAL_TYPE, &changed)).unwrap();
            tx.commit().map(drop)
        }),
        ("supersede", {
            let mut r = SupersedeRequest::new(ctx(None), p_id, PROPOSAL_TYPE);
            r.properties = changed.clone();
            r.evidence = vec![Evidence::new("review.md", EvidenceMethod::HumanProvided)];
            k.supersede(r).map(drop)
        }),
        ("merge", {
            let mut r = MergeRequest::new(ctx(None), PROPOSAL_TYPE, vec![p_id, twin_id]);
            r.strategy = MergeStrategy::NewestWins;
            k.merge(r).map(drop)
        }),
        ("evolve", {
            k.evolve(
                ctx(None),
                &p_id,
                LifecycleState::Active,
                Origin::Human,
                None,
                None,
            )
            .map(drop)
        }),
    ];
    let before = k.journal_head().unwrap();
    for (what, res) in attempts {
        let e = res.expect_err(what).to_string();
        assert!(e.contains("ONT-SEC-001"), "{what}: {e}");
        assert!(!e.contains(CANARY), "{what}: {e}");
    }
    assert_eq!(k.journal_head().unwrap(), before, "a refused write landed");
    let mut stored = k.get(ctx(None), &p_id).unwrap();
    // the kernel adds the review policy in force when the proposal was made
    assert!(stored.properties.remove("governance_policy").is_some());
    assert_eq!((stored.version, stored.properties), (1, p_props));

    // discovery's path still updates it
    let mut r = update(PROPOSAL_TYPE, &changed);
    r.relationships = vec![edge(EVIDENCES, e_id, Direction::Inbound)];
    assert_eq!(write(&k, r).unwrap().version, 2);
}

/// An `EVIDENCES` edge, once stored, is discovery's to change: another write may not drop it
/// from the object that carries it, even an object of an ordinary type.
#[test]
fn an_evidences_edge_is_not_dropped_outside_discovery() {
    let k = kernel();
    let (_, e_props, e_id) = records(None)[1].clone();
    write(&k, create(EVIDENCE_TYPE, None, Some(e_id), e_props)).unwrap();
    let mut note = create("note", None, None, PropertyMap::new());
    note.properties.insert("n".into(), Value::Int(1));
    note.relationships = vec![edge(EVIDENCES, e_id, Direction::Inbound)];
    let id = write(&k, note).unwrap().koid;
    let without_edge = || {
        let mut r = RememberRequest::update(ctx(None), id, meta("note", None));
        r.properties.insert("n".into(), Value::Int(2));
        r
    };
    let before = k.journal_head().unwrap();
    refused_with(
        k.transact(vec![TransactionOp::new(ctx(None), without_edge())]),
        "ONT-SEC-001",
    );
    refused_with(k.remember(without_edge()), "ONT-SEC-001");
    assert_eq!(k.journal_head().unwrap(), before, "a refused write landed");
    let stored = k.get(ctx(None), &id).unwrap();
    assert_eq!(
        stored.relationships,
        vec![edge(EVIDENCES, e_id, Direction::Inbound)]
    );
}

/// A write that leaves an object's `EVIDENCES` edges exactly as stored changes nothing that is
/// discovery's: a schema migration, or any update keeping them, still goes through.
#[test]
fn an_update_keeping_an_evidences_edge_goes_through() {
    let k = kernel();
    let (_, e_props, e_id) = records(None)[1].clone();
    write(&k, create(EVIDENCE_TYPE, None, Some(e_id), e_props)).unwrap();
    let kept = vec![edge(EVIDENCES, e_id, Direction::Inbound)];
    let mut note = create("note", None, None, PropertyMap::new());
    note.properties.insert("n".into(), Value::Int(1));
    note.relationships = kept.clone();
    let id = write(&k, note).unwrap().koid;
    let mut r = RememberRequest::update(ctx(None), id, meta("note", None));
    r.properties.insert("n".into(), Value::Int(2));
    r.relationships = kept.clone();
    let done = k.transact(vec![TransactionOp::new(ctx(None), r)]).unwrap();
    assert_eq!(done[0].version, 2);
    let stored = k.get(ctx(None), &id).unwrap();
    assert_eq!(
        (stored.properties["n"].clone(), stored.relationships),
        (Value::Int(2), kept)
    );
}

/// PR 12: a run's warnings are recorded but never part of its id — the same run re-recorded with
/// different warnings is the same run, and a run stored by an older binary (no warnings key)
/// decodes to an empty list.
#[test]
fn run_warnings_ride_the_record_but_never_its_id() {
    let mut base = a_run();
    let id = base.id(None);
    let mut with_warnings = base.clone();
    with_warnings.warnings = vec!["identity_overlap: the last pairs are not compared".into()];
    assert_eq!(
        with_warnings.id(None),
        id,
        "warnings never change the run id"
    );
    let round = RunDef::from_property_map(&with_warnings.to_property_map()).unwrap();
    assert_eq!(round.warnings, with_warnings.warnings);
    // an older binary's record: no warnings key decodes to an empty list
    let mut old = with_warnings.to_property_map();
    old.remove("warnings");
    let back = RunDef::from_property_map(&old).unwrap();
    assert!(back.warnings.is_empty());
    let _ = base.warnings.clear();
}
