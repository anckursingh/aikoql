//! An ontology's terms, metrics, dimensions, rules and constraints are checked in stages, each
//! finding reported as a stable diagnostic code naming the section and item, never a stored value.

mod ontology_shop;
use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::{ConstraintCheck, MetricExpr, OntologyDef, SemanticRef};
use ontology_shop::*;

const CANARY: &str = "CANARY-51c7";

/// An edit that breaks one item of a fixture.
type Edit = fn(&mut OntologyDef);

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

/// The shop as a discovered or legacy ontology stores it: no class lists its properties, so every
/// property definition applies to every class.
fn legacy_shop() -> OntologyDef {
    let mut def = shop();
    for c in def.classes.values_mut() {
        c.properties.clear();
    }
    def
}

#[test]
fn a_legacy_ontologys_properties_belong_to_every_class() {
    // the registry's rule: when no class declares a property, every definition applies to every
    // class; validation must agree, or a discovered ontology could never hold a metric
    assert_eq!(found(&legacy_shop()), vec![]);
    // an unknown class or property is still unresolved
    let mut def = legacy_shop();
    def.metrics[0].expression = agg(AggFunc::Sum, prop("Invoice", "amount"));
    assert!(
        has(&def, "ONT-STRUCT-007", "metrics", 0),
        "{:?}",
        found(&def)
    );
    let mut def = legacy_shop();
    def.metrics[0].expression = agg(AggFunc::Sum, prop("Order", "nope"));
    assert!(
        has(&def, "ONT-STRUCT-007", "metrics", 0),
        "{:?}",
        found(&def)
    );
    // once any class declares its properties, the others' lists are exact
    let mut def = legacy_shop();
    def.classes.get_mut("Customer").unwrap().properties = vec!["region".into()];
    assert!(
        has(&def, "ONT-STRUCT-007", "metrics", 0),
        "{:?}",
        found(&def)
    );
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
    def.metrics[0].dimensions = vec!["nope".into()];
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
