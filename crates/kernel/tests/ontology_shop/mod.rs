//! A small shop ontology shared by the ontology validation tests.
#![allow(dead_code)]

use aikoql_kernel::knowledge::diagnostics::Diagnostic;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
use aikoql_kernel::knowledge::ontology::PropertyDef;
use aikoql_kernel::{
    Aggregation, ClassDef, ConstraintCheck, ConstraintDef, ConstraintSeverity, DefinitionStatus,
    DimensionDef, MetricDef, MetricExpr, OnEmpty, OntologyDef, RelDef, RuleDef, SemanticRef,
    TermAlias, TermDef,
};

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
