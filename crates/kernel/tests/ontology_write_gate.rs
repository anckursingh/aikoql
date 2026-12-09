//! Every kernel write of an ontology is decoded and validated, whichever tool makes it, so a
//! metric with a type error can never be stored and then break every later load of its scope.

mod ontology_shop;
use aikoql_kernel::knowledge::governance::Publication;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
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

fn meta(tags: &[&str]) -> Metadata {
    Metadata {
        type_name: ONTOLOGY_TYPE.into(),
        tenant: None,
        schema_version: 1,
        tags: tags.iter().map(|t| t.to_string()).collect(),
    }
}

fn save(k: &Kernel, koid: Option<KOID>, def: &OntologyDef, tags: &[&str]) -> KResult<KOID> {
    let expected = koid.map_or(0, |id| k.get(ctx(), &id).unwrap().version);
    k.publish_ontology(Publication::direct(
        ctx(),
        koid,
        expected,
        meta(tags),
        def.to_property_map(),
    ))
    .map(|p| p.koid)
}

fn mistyped() -> OntologyDef {
    let mut def = shop();
    // text plus a number
    def.metrics[0].expression = agg(
        AggFunc::Sum,
        MetricExpr::Arith {
            op: ArithOp::Add,
            left: Box::new(prop("Order", "status")),
            right: Box::new(lit(Literal::Int(1))),
        },
    );
    def
}

#[test]
fn a_remembered_ontology_that_does_not_validate_is_refused() {
    let k = kernel();
    let err = save(&k, None, &mistyped(), &[]).expect_err("refused");
    assert!(err.to_string().contains("ONT-TYPE-001"), "{err}");
    let id = save(&k, None, &shop(), &[]).expect("a valid one saves");
    let err = save(&k, Some(id), &mistyped(), &[]).expect_err("an update is refused too");
    assert!(err.to_string().contains("ONT-TYPE-001"), "{err}");
    // a warning never refuses
    let mut warned = shop();
    warned.metrics[2].expression = MetricExpr::Arith {
        op: ArithOp::Div,
        left: Box::new(MetricExpr::Metric("revenue".into())),
        right: Box::new(lit(Literal::Int(0))),
    };
    save(&k, Some(id), &warned, &[]).expect("saved with a warning");
}

#[test]
fn an_integer_literal_past_what_studio_can_round_trip_is_refused() {
    // JavaScript numbers hold integers exactly only up to 2^53
    let k = kernel();
    for n in [(1i64 << 53) + 1, -(1i64 << 53) - 1, i64::MAX] {
        let mut def = shop();
        def.metrics[0].expression = MetricExpr::Arith {
            op: ArithOp::Mul,
            left: Box::new(agg(AggFunc::Sum, prop("Order", "amount"))),
            right: Box::new(lit(Literal::Int(n))),
        };
        let err = save(&k, None, &def, &[]).expect_err("refused");
        assert!(err.to_string().contains("ONT-TYPE-005"), "{n}: {err}");
    }
    let mut def = shop();
    def.metrics[0].expression = MetricExpr::Arith {
        op: ArithOp::Mul,
        left: Box::new(agg(AggFunc::Sum, prop("Order", "amount"))),
        right: Box::new(lit(Literal::Int(1i64 << 53))),
    };
    save(&k, None, &def, &[]).expect("2^53 itself is exact");
}

#[test]
fn a_transaction_holding_an_invalid_ontology_writes_nothing() {
    let k = kernel();
    let mut bad = RememberRequest::create(ctx(), meta(&[]));
    bad.properties = mistyped().to_property_map();
    let other = RememberRequest::create(
        ctx(),
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    let err = k
        .transact(vec![
            TransactionOp::new(ctx(), other),
            TransactionOp::new(ctx(), bad),
        ])
        .expect_err("refused");
    assert!(err.to_string().contains("ONT-TYPE-001"), "{err}");
    let ontologies = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), ONTOLOGY_TYPE)
        .unwrap();
    let notes = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), "note")
        .unwrap();
    assert!(
        ontologies.is_empty() && notes.is_empty(),
        "nothing of the transaction was stored"
    );
}
