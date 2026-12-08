//! An ontology's terms, metrics, dimensions, rules and constraints are checked in stages, each
//! finding reported as a stable diagnostic code naming the section and item, never a stored value.

use aikoql_kernel::knowledge::diagnostics::Diagnostic;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
use aikoql_kernel::knowledge::ontology::PropertyDef;
use aikoql_kernel::{
    Aggregation, ClassDef, ConstraintCheck, ConstraintDef, ConstraintSeverity, DefinitionStatus,
    DimensionDef, MetricDef, MetricExpr, OnEmpty, OntologyDef, RelDef, RuleDef, SemanticRef,
    TermAlias, TermDef,
};

const CANARY: &str = "CANARY-51c7";

/// An edit that breaks one item of a fixture.
type Edit = fn(&mut OntologyDef);

pub fn class(def: &mut OntologyDef, name: &str, props: &[(&str, &str)]) {
    def.classes.insert(
        name.into(),
        ClassDef {
            name: name.into(),
            properties: props.iter().map(|(p, _)| p.to_string()).collect(),
            ..Default::default()
        },
    );
    for (p, ty) in props {
        def.property_defs.insert(
            p.to_string(),
            PropertyDef {
                name: p.to_string(),
                value_type: ty.to_string(),
                nullable: true,
                ..Default::default()
            },
        );
    }
}

pub fn prop(class: &str, property: &str) -> MetricExpr {
    MetricExpr::Property {
        class: class.into(),
        property: property.into(),
    }
}

pub fn pref(class: &str, property: &str) -> SemanticRef {
    SemanticRef::Property {
        class: class.into(),
        property: property.into(),
    }
}

pub fn agg(func: AggFunc, arg: MetricExpr) -> MetricExpr {
    MetricExpr::Agg {
        func,
        arg: Box::new(arg),
        filter: None,
    }
}

pub fn lit(value: Literal) -> MetricExpr {
    MetricExpr::Literal {
        value,
        unit: None,
        currency: None,
    }
}

pub fn metric(id: &str, expression: MetricExpr, aggregation: Aggregation) -> MetricDef {
    MetricDef {
        id: id.into(),
        name: id.into(),
        aliases: vec![],
        description: None,
        expression,
        grain: vec![SemanticRef::Class("Order".into())],
        dimensions: vec!["region".into()],
        filters: vec![],
        unit: None,
        aggregation: Some(aggregation),
        time: None,
        on_empty: Some(OnEmpty::Zero),
        evidence_refs: vec![],
        certification: None,
        status: DefinitionStatus::Draft,
    }
}

/// A small shop: orders placed by customers, with revenue, order count and average order value.
pub fn shop() -> OntologyDef {
    let mut def = OntologyDef {
        namespace: "shop".into(),
        version: "1".into(),
        ..Default::default()
    };
    class(
        &mut def,
        "Order",
        &[
            ("amount", "Float"),
            ("quantity", "Int"),
            ("status", "Text"),
            ("placed_at", "DateTime"),
        ],
    );
    class(&mut def, "Customer", &[("region", "Text")]);
    let amount = def.property_defs.get_mut("amount").unwrap();
    amount.currency = Some("EUR".into());
    amount.decimal = Some((12, 2));
    def.insert_relationship(RelDef {
        name: "placed_by".into(),
        domain: Some("Order".into()),
        range: Some("Customer".into()),
        ..Default::default()
    });
    def.dimensions.push(DimensionDef {
        id: "region".into(),
        name: "Region".into(),
        aliases: vec![],
        description: None,
        property: pref("Customer", "region"),
        levels: vec![],
        unit: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Draft,
    });
    def.metrics.push(metric(
        "revenue",
        agg(AggFunc::Sum, prop("Order", "amount")),
        Aggregation::Additive,
    ));
    def.metrics.push(metric(
        "order_count",
        agg(AggFunc::Count, prop("Order", "status")),
        Aggregation::Additive,
    ));
    let mut aov = metric(
        "aov",
        MetricExpr::Arith {
            op: ArithOp::Div,
            left: Box::new(MetricExpr::Metric("revenue".into())),
            right: Box::new(MetricExpr::Metric("order_count".into())),
        },
        Aggregation::Derived,
    );
    aov.on_empty = Some(OnEmpty::Null);
    def.metrics.push(aov);
    def.terms.push(TermDef {
        id: "turnover".into(),
        label: "Turnover".into(),
        aliases: vec![TermAlias {
            text: "Umsatz".into(),
            locale: Some("de".into()),
            preferred: false,
            source: None,
        }],
        description: None,
        refers_to: SemanticRef::Metric("revenue".into()),
        locale: Some("en".into()),
        domain: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Draft,
    });
    def.constraints.push(ConstraintDef {
        id: "status_values".into(),
        check: ConstraintCheck::AllowedValues {
            property: pref("Order", "status"),
            values: vec!["open".into(), "paid".into()],
        },
        severity: ConstraintSeverity::Error,
        status: DefinitionStatus::Draft,
    });
    def.rules.push(RuleDef {
        id: "order_lifecycle".into(),
        name: "Order lifecycle".into(),
        statement: "An order is open until it is paid.".into(),
        applies_to: SemanticRef::Class("Order".into()),
        constraints: vec!["status_values".into()],
        status: DefinitionStatus::Draft,
    });
    def
}

/// `(code, section, item)` of every diagnostic.
pub fn found(def: &OntologyDef) -> Vec<(String, String, Option<usize>)> {
    def.diagnostics()
        .iter()
        .map(|d: &Diagnostic| (d.code().to_string(), d.section().to_string(), d.element()))
        .collect()
}

fn has(def: &OntologyDef, code: &str, section: &str, item: usize) -> bool {
    found(def).contains(&(code.into(), section.into(), Some(item)))
}

#[test]
fn the_shop_is_clean() {
    assert_eq!(found(&shop()), vec![]);
    let back = OntologyDef::from_property_map(&shop().to_property_map()).expect("saves");
    assert_eq!(back, shop());
}

#[test]
fn ids_are_well_formed_and_unique() {
    for bad in ["", "1abc", "has space", "a/b", &"x".repeat(129)] {
        let mut def = shop();
        def.metrics[0].id = bad.to_string();
        assert!(
            has(&def, "ONT-STRUCT-005", "metrics", 0),
            "{bad:?}: {:?}",
            found(&def)
        );
    }
    let mut def = shop();
    def.terms.push(def.terms[0].clone());
    assert!(has(&def, "ONT-STRUCT-006", "terms", 1), "{:?}", found(&def));
    // one id in two sections is two definitions, not a clash
    let mut def = shop();
    def.terms[0].id = "revenue".into();
    assert_eq!(found(&def), vec![]);
}

#[test]
fn references_resolve() {
    let cases: Vec<(&str, usize, Edit)> = vec![
        ("terms", 0, |d| {
            d.terms[0].refers_to = SemanticRef::Metric(CANARY.into())
        }),
        ("terms", 0, |d| d.terms[0].refers_to = pref("Order", CANARY)),
        ("terms", 0, |d| {
            d.terms[0].refers_to = pref("Customer", "amount")
        }),
        ("terms", 0, |d| {
            d.terms[0].refers_to = SemanticRef::Relationship {
                name: CANARY.into(),
                domain: None,
            }
        }),
        ("metrics", 0, |d| {
            d.metrics[0].grain = vec![SemanticRef::Class(CANARY.into())]
        }),
        ("metrics", 0, |d| {
            d.metrics[0].dimensions = vec![CANARY.into()]
        }),
        ("metrics", 0, |d| {
            d.metrics[0].expression = agg(AggFunc::Sum, prop(CANARY, "amount"))
        }),
        ("metrics", 2, |d| {
            d.metrics[2].expression = MetricExpr::Metric(CANARY.into())
        }),
        ("dimensions", 0, |d| {
            d.dimensions[0].property = pref("Customer", CANARY)
        }),
        ("rules", 0, |d| {
            d.rules[0].applies_to = SemanticRef::Class(CANARY.into())
        }),
        ("rules", 0, |d| d.rules[0].constraints = vec![CANARY.into()]),
        ("constraints", 0, |d| {
            d.constraints[0].check = ConstraintCheck::Required {
                property: pref(CANARY, "status"),
            }
        }),
        ("constraints", 0, |d| {
            d.constraints[0].check = ConstraintCheck::Unique {
                class: "Order".into(),
                properties: vec![CANARY.into()],
            }
        }),
        ("constraints", 0, |d| {
            d.constraints[0].check = ConstraintCheck::RequiresMapping {
                class: CANARY.into(),
            }
        }),
    ];
    for (i, (section, item, edit)) in cases.into_iter().enumerate() {
        let mut def = shop();
        edit(&mut def);
        assert!(
            has(&def, "ONT-STRUCT-007", section, item),
            "case {i}: {:?}",
            found(&def)
        );
    }
}

#[test]
fn an_inherited_property_resolves() {
    let mut def = shop();
    class(&mut def, "BigOrder", &[]);
    def.classes.get_mut("BigOrder").unwrap().parent = Some("Order".into());
    def.terms[0].refers_to = pref("BigOrder", "amount");
    assert_eq!(found(&def), vec![]);
}

#[test]
fn required_text_is_not_empty() {
    let cases: Vec<(&str, Edit)> = vec![
        ("metrics", |d| d.metrics[0].name = " ".into()),
        ("terms", |d| d.terms[0].label = String::new()),
        ("terms", |d| d.terms[0].aliases[0].text = String::new()),
        ("dimensions", |d| d.dimensions[0].name = String::new()),
        ("rules", |d| d.rules[0].statement = "  ".into()),
        ("constraints", |d| {
            d.constraints[0].check = ConstraintCheck::AllowedValues {
                property: pref("Order", "status"),
                values: vec![],
            }
        }),
        ("constraints", |d| {
            d.constraints[0].check = ConstraintCheck::Unique {
                class: "Order".into(),
                properties: vec![],
            }
        }),
    ];
    for (i, (section, edit)) in cases.into_iter().enumerate() {
        let mut def = shop();
        edit(&mut def);
        assert!(
            has(&def, "ONT-STRUCT-008", section, 0),
            "case {i}: {:?}",
            found(&def)
        );
    }
}

#[test]
fn ambiguous_metric_rejected() {
    let mut def = shop();
    def.metrics[0].aggregation = None;
    assert!(
        has(&def, "ONT-METRIC-001", "metrics", 0),
        "{:?}",
        found(&def)
    );
    let mut def = shop();
    def.metrics[1].on_empty = None;
    assert!(
        has(&def, "ONT-METRIC-001", "metrics", 1),
        "{:?}",
        found(&def)
    );
}

#[test]
fn diagnostics_come_in_a_fixed_order() {
    let mut def = shop();
    def.rules[0].constraints = vec!["nope".into()];
    def.terms[0].refers_to = SemanticRef::Metric("nope".into());
    def.metrics[1].aggregation = None;
    def.metrics[0].grain = vec![SemanticRef::Class("Nope".into())];
    let sections: Vec<String> = found(&def).into_iter().map(|(_, s, _)| s).collect();
    assert_eq!(sections, vec!["terms", "metrics", "metrics", "rules"]);
    assert_eq!(found(&def), found(&def.clone()));
}

#[test]
fn diagnostic_never_echoes_a_literal_or_stored_value() {
    let mut def = shop();
    def.metrics[0].filters = vec![MetricExpr::Compare {
        op: aikoql_kernel::knowledge::metric::CmpOp::Eq,
        left: Box::new(prop("Order", "status")),
        right: Box::new(lit(Literal::Int(7))),
    }];
    def.terms[0].aliases[0].text = CANARY.into();
    def.terms[0].refers_to = SemanticRef::Class(CANARY.into());
    def.metrics[1].expression = agg(AggFunc::Sum, prop("Order", CANARY));
    def.constraints[0].check = ConstraintCheck::AllowedValues {
        property: pref("Order", CANARY),
        values: vec![CANARY.into()],
    };
    let ds = def.diagnostics();
    assert!(ds.len() >= 3, "{ds:?}");
    for d in &ds {
        let text = format!("{d} {d:?}");
        assert!(!text.contains(CANARY), "{text}");
    }
    let err = OntologyDef::from_property_map(&def.to_property_map())
        .expect_err("refused")
        .to_string();
    assert!(!err.contains(CANARY), "{err}");
}

#[test]
fn a_save_is_refused_on_an_error_and_names_its_code() {
    let mut def = shop();
    def.rules[0].constraints = vec!["nope".into()];
    let err = OntologyDef::from_property_map(&def.to_property_map())
        .expect_err("refused")
        .to_string();
    assert!(
        err.contains("ONT-STRUCT-007") && err.contains("rules"),
        "{err}"
    );
}
