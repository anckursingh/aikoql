//! Metric semantics: a grain says what one value is about, the aggregation class must match the
//! expression, a non-additive metric is never summed again, a semi-additive one never across the
//! dimension it cannot sum over, and a derived metric combines metrics of one grain.

mod ontology_shop;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
use aikoql_kernel::{
    Aggregation, DefinitionStatus, DimensionDef, MetricDef, MetricExpr, OntologyDef, PeriodValue,
    SemanticRef, TimeSemantics,
};
use ontology_shop::*;

fn mref(id: &str) -> MetricExpr {
    MetricExpr::Metric(id.into())
}

fn on(def: &OntologyDef, i: usize) -> Vec<String> {
    found(def)
        .into_iter()
        .filter(|(_, s, x)| s == "metrics" && *x == Some(i))
        .map(|(c, _, _)| c)
        .collect()
}

/// The shop with a `date` dimension and an account balance that cannot be summed over time.
fn with_date() -> OntologyDef {
    let mut def = shop();
    class(
        &mut def,
        "Account",
        &[
            ("account_id", "Text"),
            ("balance", "Int"),
            ("as_of", "DateTime"),
        ],
    );
    def.dimensions.push(DimensionDef {
        id: "date".into(),
        name: "Date".into(),
        aliases: vec![],
        description: None,
        property: pref("Account", "as_of"),
        levels: vec![],
        unit: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Draft,
    });
    let mut balance = metric(
        "balance",
        agg(AggFunc::Sum, prop("Account", "balance")),
        Aggregation::SemiAdditive {
            non_additive_over: vec!["date".into()],
            period_value: PeriodValue::LastInPeriod,
            entity: pref("Account", "account_id"),
        },
    );
    balance.grain = vec![
        SemanticRef::Class("Account".into()),
        SemanticRef::Dimension("date".into()),
    ];
    balance.dimensions = vec!["date".into()];
    def.metrics.push(balance);
    def
}

fn with(m: MetricDef) -> (OntologyDef, usize) {
    let mut def = with_date();
    def.metrics.push(m);
    let i = def.metrics.len() - 1;
    (def, i)
}

#[test]
fn the_fixtures_are_clean() {
    assert_eq!(found(&shop()), vec![]);
    assert_eq!(found(&with_date()), vec![]);
}

#[test]
fn invalid_grain_rejected() {
    let bad_grains = [
        vec![],
        vec![SemanticRef::Metric("revenue".into())],
        vec![SemanticRef::Relationship {
            name: "placed_by".into(),
            domain: None,
        }],
        // a dimension the metric is not sliced by
        vec![SemanticRef::Dimension("date".into())],
    ];
    for g in bad_grains {
        let mut m = metric(
            "probe",
            agg(AggFunc::Sum, prop("Order", "amount")),
            Aggregation::Additive,
        );
        m.grain = g.clone();
        let (def, i) = with(m);
        assert!(
            on(&def, i).contains(&"ONT-METRIC-003".into()),
            "{g:?}: {:?}",
            on(&def, i)
        );
    }
    let mut m = metric(
        "probe",
        agg(AggFunc::Sum, prop("Order", "amount")),
        Aggregation::Additive,
    );
    m.grain = vec![
        pref("Order", "status"),
        SemanticRef::Dimension("region".into()),
    ];
    let (def, i) = with(m);
    assert_eq!(on(&def, i), Vec::<String>::new());
}

#[test]
fn aggregation_class_matches_the_expression() {
    let cases = [
        (
            agg(AggFunc::Avg, prop("Order", "amount")),
            Aggregation::Additive,
        ),
        (
            agg(AggFunc::CountDistinct, prop("Order", "status")),
            Aggregation::Additive,
        ),
        (
            agg(AggFunc::Max, prop("Order", "quantity")),
            Aggregation::Additive,
        ),
        (
            MetricExpr::Arith {
                op: ArithOp::Div,
                left: Box::new(agg(AggFunc::Sum, prop("Order", "amount"))),
                right: Box::new(agg(AggFunc::Count, prop("Order", "status"))),
            },
            Aggregation::Additive,
        ),
        // derived means computed from metrics, not from rows
        (
            agg(AggFunc::Sum, prop("Order", "amount")),
            Aggregation::Derived,
        ),
        (mref("aov"), Aggregation::Additive),
    ];
    for (e, a) in cases {
        let (def, i) = with(metric("probe", e.clone(), a.clone()));
        assert!(
            on(&def, i).contains(&"ONT-METRIC-006".into()),
            "{e:?} {a:?}: {:?}",
            on(&def, i)
        );
    }
    let fine = [
        (
            MetricExpr::Arith {
                op: ArithOp::Sub,
                left: Box::new(agg(AggFunc::Sum, prop("Order", "amount"))),
                right: Box::new(agg(AggFunc::Sum, prop("Order", "amount"))),
            },
            Aggregation::Additive,
        ),
        (
            MetricExpr::Arith {
                op: ArithOp::Mul,
                left: Box::new(lit(Literal::Int(2))),
                right: Box::new(agg(AggFunc::Count, prop("Order", "status"))),
            },
            Aggregation::Additive,
        ),
        (mref("revenue"), Aggregation::Additive),
        (
            agg(AggFunc::Avg, prop("Order", "amount")),
            Aggregation::NonAdditive,
        ),
    ];
    for (e, a) in fine {
        let (def, i) = with(metric("probe", e.clone(), a.clone()));
        assert_eq!(on(&def, i), Vec::<String>::new(), "{e:?} {a:?}");
    }
}

#[test]
fn non_additive_reaggregation_rejected() {
    for inner in ["aov", "avg_amount"] {
        for func in [AggFunc::Sum, AggFunc::Avg] {
            let mut def = with_date();
            def.metrics.push(metric(
                "avg_amount",
                agg(AggFunc::Avg, prop("Order", "amount")),
                Aggregation::NonAdditive,
            ));
            def.metrics.push(metric(
                "probe",
                agg(func, mref(inner)),
                Aggregation::NonAdditive,
            ));
            let i = def.metrics.len() - 1;
            assert!(
                on(&def, i).contains(&"ONT-METRIC-004".into()),
                "{inner} {func:?}: {:?}",
                on(&def, i)
            );
        }
    }
    // summing an additive metric again is fine; so is the max of an average
    let (def, i) = with(metric(
        "probe",
        agg(AggFunc::Sum, mref("revenue")),
        Aggregation::Additive,
    ));
    assert_eq!(on(&def, i), Vec::<String>::new());
    let (def, i) = with(metric(
        "probe",
        agg(AggFunc::Max, mref("aov")),
        Aggregation::NonAdditive,
    ));
    assert_eq!(on(&def, i), Vec::<String>::new());
}

#[test]
fn semi_additive_over_disallowed_dimension_rejected() {
    // summing balances over every date double-counts money
    let mut total = metric(
        "probe",
        agg(AggFunc::Sum, mref("balance")),
        Aggregation::NonAdditive,
    );
    total.grain = vec![SemanticRef::Class("Account".into())];
    let (def, i) = with(total.clone());
    assert!(
        on(&def, i).contains(&"ONT-METRIC-005".into()),
        "{:?}",
        on(&def, i)
    );
    // per date, summing over accounts is what semi-additive allows
    total.grain.push(SemanticRef::Dimension("date".into()));
    total.dimensions = vec!["date".into()];
    let (def, i) = with(total);
    assert_eq!(on(&def, i), Vec::<String>::new());
    // a semi-additive metric must be able to slice by the dimension it cannot sum over
    let mut def = with_date();
    let b = def.metrics.iter().position(|m| m.id == "balance").unwrap();
    def.metrics[b].dimensions = vec![];
    def.metrics[b].grain = vec![SemanticRef::Class("Account".into())];
    assert!(
        on(&def, b).contains(&"ONT-METRIC-005".into()),
        "{:?}",
        on(&def, b)
    );
}

#[test]
fn derived_metrics_combine_one_grain() {
    let mut per_customer = metric(
        "per_customer",
        agg(AggFunc::Count, prop("Customer", "region")),
        Aggregation::Additive,
    );
    per_customer.grain = vec![SemanticRef::Class("Customer".into())];
    let mut def = with_date();
    def.metrics.push(per_customer);
    def.metrics.push(metric(
        "probe",
        MetricExpr::Arith {
            op: ArithOp::Div,
            left: Box::new(mref("revenue")),
            right: Box::new(mref("per_customer")),
        },
        Aggregation::Derived,
    ));
    let i = def.metrics.len() - 1;
    assert!(
        on(&def, i).contains(&"ONT-METRIC-007".into()),
        "{:?}",
        on(&def, i)
    );
}

// ---- C7: semi-additive over the metric's own time ----------------------------------------------

fn balance_over_time() -> MetricDef {
    let mut m = metric(
        "closing",
        agg(AggFunc::Sum, prop("Account", "balance")),
        Aggregation::SemiAdditive {
            non_additive_over: vec!["time".into()],
            period_value: PeriodValue::CarryForward,
            entity: pref("Account", "account_id"),
        },
    );
    m.grain = vec![SemanticRef::Class("Account".into())];
    m.dimensions = vec![];
    m.time = Some(TimeSemantics {
        time: pref("Account", "as_of"),
        timezone: "UTC".into(),
    });
    m
}

#[test]
fn semi_additive_over_time_needs_the_metric_s_time_and_an_entity_of_its_grain() {
    let (def, i) = with(balance_over_time());
    assert_eq!(on(&def, i), Vec::<String>::new(), "time is not a dimension");

    let mut no_time = balance_over_time();
    no_time.time = None;
    let (def, i) = with(no_time);
    assert!(
        on(&def, i).contains(&"ONT-METRIC-008".into()),
        "{:?}",
        on(&def, i)
    );

    for entity in [
        pref("Order", "amount"),
        pref("Account", "nowhere"),
        SemanticRef::Class("Account".into()),
    ] {
        let mut m = balance_over_time();
        if let Some(Aggregation::SemiAdditive { entity: e, .. }) = &mut m.aggregation {
            *e = entity.clone();
        }
        let (def, i) = with(m);
        assert!(
            on(&def, i).contains(&"ONT-METRIC-008".into()),
            "{entity:?}: {:?}",
            on(&def, i)
        );
    }
}
