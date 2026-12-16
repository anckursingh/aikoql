//! Imported ontology candidates can be published only through approved batch adoption.

use aikoql_kernel::knowledge::governance::{ImportBatchAdoption, Publication, Review, ReviewKind};
use aikoql_kernel::knowledge::ontology::{ClassDef, OntologyDef, PropertyDef, ONTOLOGY_TYPE};
use aikoql_kernel::knowledge::proposal::{
    Basis, EvidenceDef, EvidenceKind, ProposalDef, ProposalKind, RunDef, EVIDENCE_TYPE,
    PROPOSAL_TYPE, RUN_TYPE,
};
use aikoql_kernel::*;
use std::sync::Arc;

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        42,
    )
    .unwrap()
}

fn definition() -> OntologyDef {
    let mut def = OntologyDef {
        namespace: "shop".into(),
        version: "1".into(),
        ..OntologyDef::default()
    };
    def.classes.insert(
        "Order".into(),
        ClassDef {
            name: "Order".into(),
            ..ClassDef::default()
        },
    );
    def
}

fn publication(def: OntologyDef, koid: Option<KOID>, expected: u64) -> Publication {
    Publication::direct(
        Subject::with_roles("alice", &["admin"]),
        koid,
        expected,
        Metadata {
            type_name: ONTOLOGY_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: Vec::new(),
        },
        def.to_property_map(),
    )
}

#[test]
fn import_batch_decision_without_approved_proposals_is_rejected() {
    let k = kernel();
    let first = k
        .publish_ontology(publication(definition(), None, 0))
        .unwrap();
    let mut next = definition();
    next.version = "2".into();
    next.classes.insert(
        "Customer".into(),
        ClassDef {
            name: "Customer".into(),
            ..ClassDef::default()
        },
    );
    let mut request = publication(next, Some(first.koid), first.version);
    request.decision.kind = "import_batch".into();
    assert!(k.publish_ontology(request).is_err());
}

#[test]
fn direct_publication_cannot_claim_imported_origin() {
    let k = kernel();
    let mut def = definition();
    def.origin = Some(aikoql_kernel::knowledge::ontology::OntologyOrigin::Imported);
    assert!(k.publish_ontology(publication(def, None, 0)).is_err());
}

fn imported_class_proposal(k: &Kernel) -> KOID {
    imported_proposal(
        k,
        ProposalKind::Class,
        Value::Map([("name".into(), Value::Text("Order".into()))].into()),
    )
}

fn imported_proposal(k: &Kernel, kind: ProposalKind, candidate: Value) -> KOID {
    let mut run = RunDef {
        proposal_count: 1,
        created_at: 10_000,
        policies: vec!["ossie_0_3_import/0.3.0.dev0/test".into()],
        ..RunDef::default()
    };
    let run_id = run.id(None);
    let p = ProposalDef {
        namespace: "shop".into(),
        kind,
        candidate,
        method: "ossie_0_3_import".into(),
        method_version: "0.3.0.dev0".into(),
        basis: Basis::ImportedDeclaration,
        policy_version: "ossie_0_3_import/0.3.0.dev0".into(),
        run: run_id,
        created_at: 10_000,
        ..ProposalDef::default()
    };
    let id = p.id(None).unwrap();
    run.proposal_ids = vec![id];
    run.proposal_order = vec![id];
    let mut request = RememberRequest::create(
        Subject::with_roles("importer", &["admin"]),
        Metadata {
            type_name: PROPOSAL_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: Vec::new(),
        },
    );
    request.koid = Some(id);
    request.properties = p.to_property_map();
    request.security = Some(SecurityDescriptor {
        owner: "importer".into(),
        acl: vec![AclEntry {
            principal: "*".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    let mut run_request = RememberRequest::create(
        Subject::with_roles("importer", &["admin"]),
        Metadata {
            type_name: RUN_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: Vec::new(),
        },
    );
    run_request.koid = Some(run_id);
    run_request.properties = run.to_property_map();
    k.transact_records(vec![
        TransactionOp::new(request.context.clone(), request),
        TransactionOp::new(run_request.context.clone(), run_request),
    ])
    .unwrap();
    id
}

#[test]
fn approved_import_batch_publishes_one_imported_version() {
    let k = kernel();
    let proposal = imported_class_proposal(&k);
    let attempted = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: None,
        expected_version: 0,
        namespace: "shop".into(),
        version: "1".into(),
        proposals: vec![proposal],
        rationale: Some("reviewed source model".into()),
    };
    assert!(k.adopt_import_batch(attempted.clone()).is_err());
    k.review(Review {
        context: Subject::with_roles("requester", &["editor"]).into(),
        target: proposal,
        kind: ReviewKind::RequestReview,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    k.review(Review {
        context: Subject::with_roles("reviewer", &["ontology-reviewer"]).into(),
        target: proposal,
        kind: ReviewKind::Approve,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    let published = k.adopt_import_batch(attempted.clone()).unwrap();
    assert_eq!(
        k.adopt_import_batch(attempted).unwrap(),
        published,
        "an exact retry returns the first publication"
    );
    let head = k
        .get(
            Subject::with_roles("publisher", &["admin"]),
            &published.koid,
        )
        .unwrap();
    let def = OntologyDef::from_property_map(&head.properties).unwrap();
    assert!(def.classes.contains_key("Order"));
    assert_eq!(
        def.origin,
        Some(aikoql_kernel::knowledge::ontology::OntologyOrigin::Imported)
    );
    assert_eq!(published.version, 1);
}

#[test]
fn imported_batch_rejects_substituted_proposal_with_same_run_and_count() {
    let k = kernel();
    let original = imported_class_proposal(&k);
    let stored = k
        .get(Subject::with_roles("importer", &["admin"]), &original)
        .unwrap();
    let mut substitute = ProposalDef::from_property_map(&stored.properties).unwrap();
    substitute.candidate = Value::Map([("name".into(), Value::Text("Customer".into()))].into());
    let replacement_id = substitute.id(None).unwrap();
    let mut request = RememberRequest::create(
        Subject::with_roles("importer", &["admin"]),
        Metadata {
            type_name: PROPOSAL_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: Vec::new(),
        },
    );
    request.koid = Some(replacement_id);
    request.properties = substitute.to_property_map();
    request.security = Some(SecurityDescriptor {
        owner: "importer".into(),
        acl: vec![AclEntry {
            principal: "*".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.transact_records(vec![TransactionOp::new(request.context.clone(), request)])
        .unwrap();
    k.review(Review {
        context: Subject::with_roles("requester", &["editor"]).into(),
        target: replacement_id,
        kind: ReviewKind::RequestReview,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    k.review(Review {
        context: Subject::with_roles("reviewer", &["ontology-reviewer"]).into(),
        target: replacement_id,
        kind: ReviewKind::Approve,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    let attempt = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: None,
        expected_version: 0,
        namespace: "shop".into(),
        version: "1".into(),
        proposals: vec![replacement_id],
        rationale: Some("reviewed source model".into()),
    };
    assert!(
        k.adopt_import_batch(attempt).is_err(),
        "approved replacement must not stand in for the recorded proposal"
    );
}

#[test]
fn recorded_import_run_manifest_cannot_be_replaced() {
    let k = kernel();
    let original = imported_class_proposal(&k);
    let proposal = k
        .get(Subject::with_roles("importer", &["admin"]), &original)
        .unwrap();
    let run_id = ProposalDef::from_property_map(&proposal.properties)
        .unwrap()
        .run;
    let stored = k
        .get(Subject::with_roles("importer", &["admin"]), &run_id)
        .unwrap();
    let mut run = RunDef::from_property_map(&stored.properties).unwrap();
    run.proposal_ids.clear();
    let mut request = RememberRequest::update(
        Subject::with_roles("importer", &["admin"]),
        run_id,
        stored.metadata.clone(),
    );
    request.expected_version = Some(stored.version);
    request.properties = run.to_property_map();
    assert!(
        k.transact_records(vec![TransactionOp::new(request.context.clone(), request)])
            .is_err(),
        "a recorded run must not accept a replacement manifest"
    );
}

#[test]
fn imported_batch_rejects_proposal_changed_after_approval() {
    let k = kernel();
    let proposal_id = imported_class_proposal(&k);
    k.review(Review {
        context: Subject::with_roles("requester", &["editor"]).into(),
        target: proposal_id,
        kind: ReviewKind::RequestReview,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    k.review(Review {
        context: Subject::with_roles("reviewer", &["ontology-reviewer"]).into(),
        target: proposal_id,
        kind: ReviewKind::Approve,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    let stored = k
        .get(Subject::with_roles("importer", &["admin"]), &proposal_id)
        .unwrap();
    let mut proposal = ProposalDef::from_property_map(&stored.properties).unwrap();
    proposal
        .source_refs
        .push(aikoql_kernel::knowledge::proposal::SourceRef {
            source: "unreviewed".into(),
            ..Default::default()
        });
    let mut request = RememberRequest::update(
        Subject::with_roles("importer", &["admin"]),
        proposal_id,
        stored.metadata.clone(),
    );
    request.expected_version = Some(stored.version);
    request.properties = proposal.to_property_map();
    k.transact_records(vec![TransactionOp::new(request.context.clone(), request)])
        .unwrap();
    let attempt = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: None,
        expected_version: 0,
        namespace: "shop".into(),
        version: "1".into(),
        proposals: vec![proposal_id],
        rationale: Some("reviewed source model".into()),
    };
    assert!(
        k.adopt_import_batch(attempt).is_err(),
        "approval must not authorize later proposal provenance changes"
    );
}

#[test]
fn imported_batch_rejects_evidence_changed_after_approval() {
    let k = kernel();
    let proposal_id = imported_class_proposal(&k);
    let context = Subject::with_roles("importer", &["admin"]);
    let evidence = EvidenceDef {
        subject: "/classes/0".into(),
        kind: EvidenceKind::Documentation,
        method: "ossie_0_3_import".into(),
        method_version: "0.3.0.dev0".into(),
        ..EvidenceDef::default()
    };
    let evidence_id = evidence.id(None).unwrap();
    let mut create = RememberRequest::create(
        context.clone(),
        Metadata {
            type_name: EVIDENCE_TYPE.into(),
            tenant: None,
            schema_version: 1,
            tags: Vec::new(),
        },
    );
    create.koid = Some(evidence_id);
    create.properties = evidence.to_property_map();
    create.security = Some(SecurityDescriptor {
        owner: "importer".into(),
        acl: vec![AclEntry {
            principal: "*".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.transact_records(vec![TransactionOp::new(create.context.clone(), create)])
        .unwrap();

    let stored = k.get(context.clone(), &proposal_id).unwrap();
    let mut proposal = ProposalDef::from_property_map(&stored.properties).unwrap();
    proposal.evidence_refs.push(evidence_id);
    let mut update = RememberRequest::update(context.clone(), proposal_id, stored.metadata.clone());
    update.expected_version = Some(stored.version);
    update.properties = proposal.to_property_map();
    k.transact_records(vec![TransactionOp::new(update.context.clone(), update)])
        .unwrap();

    for (actor, roles, kind) in [
        ("requester", vec!["editor"], ReviewKind::RequestReview),
        ("reviewer", vec!["ontology-reviewer"], ReviewKind::Approve),
    ] {
        k.review(Review {
            context: Subject::with_roles(actor, &roles).into(),
            target: proposal_id,
            kind,
            rationale: None,
            evidence: Vec::new(),
        })
        .unwrap();
    }
    let stored = k.get(context.clone(), &evidence_id).unwrap();
    let mut changed = EvidenceDef::from_property_map(&stored.properties).unwrap();
    changed.verification = Some("changed after approval".into());
    let mut update = RememberRequest::update(context, evidence_id, stored.metadata.clone());
    update.expected_version = Some(stored.version);
    update.properties = changed.to_property_map();
    k.transact_records(vec![TransactionOp::new(update.context.clone(), update)])
        .unwrap();

    let attempt = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: None,
        expected_version: 0,
        namespace: "shop".into(),
        version: "1".into(),
        proposals: vec![proposal_id],
        rationale: Some("reviewed source model".into()),
    };
    assert!(
        k.adopt_import_batch(attempt).is_err(),
        "import adoption must reject evidence changed after approval"
    );
}

#[test]
fn extending_import_batch_exact_retry_returns_first_version() {
    let k = kernel();
    let mut existing = definition();
    existing.classes.clear();
    existing.classes.insert(
        "Customer".into(),
        ClassDef {
            name: "Customer".into(),
            ..ClassDef::default()
        },
    );
    let first = k.publish_ontology(publication(existing, None, 0)).unwrap();
    let proposal = imported_class_proposal(&k);
    k.review(Review {
        context: Subject::with_roles("requester", &["editor"]).into(),
        target: proposal,
        kind: ReviewKind::RequestReview,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    k.review(Review {
        context: Subject::with_roles("reviewer", &["ontology-reviewer"]).into(),
        target: proposal,
        kind: ReviewKind::Approve,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    let attempted = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: Some(first.koid),
        expected_version: first.version,
        namespace: "shop".into(),
        version: "2".into(),
        proposals: vec![proposal],
        rationale: None,
    };
    let published = k.adopt_import_batch(attempted.clone()).unwrap();
    assert_eq!(k.adopt_import_batch(attempted).unwrap(), published);
    assert_eq!(published.version, first.version + 1);
}

#[test]
fn imported_class_cannot_replace_an_existing_class_during_batch_adoption() {
    let k = kernel();
    let mut existing = definition();
    existing.classes.get_mut("Order").unwrap().description = Some("legacy declaration".into());
    let first = k.publish_ontology(publication(existing, None, 0)).unwrap();
    let proposal = imported_class_proposal(&k);
    for (actor, kind) in [
        ("requester", ReviewKind::RequestReview),
        ("reviewer", ReviewKind::Approve),
    ] {
        k.review(Review {
            context: Subject::with_roles(actor, &["admin"]).into(),
            target: proposal,
            kind,
            rationale: None,
            evidence: Vec::new(),
        })
        .unwrap();
    }
    let attempt = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: Some(first.koid),
        expected_version: first.version,
        namespace: "shop".into(),
        version: "2".into(),
        proposals: vec![proposal],
        rationale: None,
    };
    assert!(
        k.adopt_import_batch(attempt).is_err(),
        "import must not replace an existing class through an additive proposal"
    );
    let head = k
        .get(Subject::with_roles("publisher", &["admin"]), &first.koid)
        .unwrap();
    let current = OntologyDef::from_property_map(&head.properties).unwrap();
    assert_eq!(
        current.classes["Order"].description.as_deref(),
        Some("legacy declaration")
    );
}

#[test]
fn imported_property_cannot_replace_an_existing_type() {
    let k = kernel();
    let mut existing = definition();
    existing
        .classes
        .get_mut("Order")
        .unwrap()
        .properties
        .push("amount".into());
    existing.property_defs.insert(
        "amount".into(),
        PropertyDef {
            name: "amount".into(),
            value_type: "Text".into(),
            ..PropertyDef::default()
        },
    );
    let first = k.publish_ontology(publication(existing, None, 0)).unwrap();
    let proposal = imported_proposal(
        &k,
        ProposalKind::Property,
        Value::Map(
            [
                ("name".into(), Value::Text("amount".into())),
                ("type".into(), Value::Text("Int".into())),
            ]
            .into(),
        ),
    );
    for (actor, kind) in [
        ("requester", ReviewKind::RequestReview),
        ("reviewer", ReviewKind::Approve),
    ] {
        k.review(Review {
            context: Subject::with_roles(actor, &["admin"]).into(),
            target: proposal,
            kind,
            rationale: None,
            evidence: Vec::new(),
        })
        .unwrap();
    }
    let attempt = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: Some(first.koid),
        expected_version: first.version,
        namespace: "shop".into(),
        version: "2".into(),
        proposals: vec![proposal],
        rationale: None,
    };
    assert!(k.adopt_import_batch(attempt).is_err());
    let head = k
        .get(Subject::with_roles("publisher", &["admin"]), &first.koid)
        .unwrap();
    let current = OntologyDef::from_property_map(&head.properties).unwrap();
    assert_eq!(current.property_defs["amount"].value_type, "Text");
}

#[test]
fn policy_change_after_import_approval_requires_new_review() {
    let k = kernel();
    let proposal = imported_class_proposal(&k);
    k.review(Review {
        context: Subject::with_roles("requester", &["editor"]).into(),
        target: proposal,
        kind: ReviewKind::RequestReview,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    k.review(Review {
        context: Subject::with_roles("reviewer", &["ontology-reviewer"]).into(),
        target: proposal,
        kind: ReviewKind::Approve,
        rationale: None,
        evidence: Vec::new(),
    })
    .unwrap();
    let policy = Value::Map([("approvals".into(), Value::Text("2".into()))].into());
    k.deploy_governance_policy(&Subject::with_roles("root", &["admin"]), "review", policy)
        .unwrap();
    let attempted = ImportBatchAdoption {
        context: Subject::with_roles("publisher", &["admin"]).into(),
        ontology: None,
        expected_version: 0,
        namespace: "shop".into(),
        version: "1".into(),
        proposals: vec![proposal],
        rationale: None,
    };
    assert!(k.adopt_import_batch(attempted).is_err());
}
