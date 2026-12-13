//! A small shop ontology shared by the ontology validation tests.
#![allow(dead_code)]

use aikoql_kernel::knowledge::diagnostics::Diagnostic;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
use aikoql_kernel::knowledge::ontology::PropertyDef;
use aikoql_kernel::{
    Aggregation, Cardinality, ClassDef, ConstraintCheck, ConstraintDef, ConstraintSeverity,
    DefinitionStatus, DimensionDef, LinkDef, MappingEntry, MetricDef, MetricExpr, OnEmpty,
    OntologyDef, RelDef, RuleDef, SemanticRef, TermAlias, TermDef, TimeSemantics,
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

// ---- PR 11: Dataset B's shape, for the planner and the executor ----------------------------

pub fn link(name: &str, column: &str, target: &str) -> LinkDef {
    LinkDef {
        name: name.into(),
        column: column.into(),
        target_source: "shop".into(),
        target_type: target.into(),
        target_column: column.into(),
        ..Default::default()
    }
}

pub fn mapping(class: &str, container: &str, links: Vec<LinkDef>) -> MappingEntry {
    MappingEntry {
        source: "shop".into(),
        physical_type: container.into(),
        class: class.into(),
        links,
        ..Default::default()
    }
}

pub fn reference(name: &str, from: &str, to: &str) -> RelDef {
    RelDef {
        name: name.into(),
        domain: Some(from.into()),
        range: Some(to.into()),
        cardinality: Some(Cardinality::ManyToOne),
        ..Default::default()
    }
}

pub fn dimension(id: &str, class: &str, property: &str) -> DimensionDef {
    DimensionDef {
        id: id.into(),
        name: id.into(),
        aliases: vec![],
        description: None,
        property: pref(class, property),
        levels: vec![],
        unit: None,
        evidence_refs: vec![],
        status: DefinitionStatus::Published,
    }
}

pub fn timed(class: &str, property: &str) -> Option<TimeSemantics> {
    Some(TimeSemantics {
        time: SemanticRef::Property {
            class: class.into(),
            property: property.into(),
        },
        timezone: "UTC".into(),
    })
}

/// Dataset B's shape: lines of orders placed by customers, every reference N:1 and mapped.
pub fn shop_b() -> OntologyDef {
    let mut d = shop();
    class(
        &mut d,
        "Customer",
        &[("region", "Text"), ("segment", "Text")],
    );
    class(
        &mut d,
        "OrderLine",
        &[("sku", "Text"), ("line_amount", "Float")],
    );
    let line = d.property_defs.get_mut("line_amount").unwrap();
    line.currency = Some("EUR".into());
    line.decimal = Some((12, 2));
    d.relationships.clear();
    d.insert_relationship(reference("placed_by", "Order", "Customer"));
    d.insert_relationship(reference("line_of", "OrderLine", "Order"));
    d.dimensions = vec![
        dimension("region", "Customer", "region"),
        dimension("segment", "Customer", "segment"),
        dimension("sku", "OrderLine", "sku"),
    ];
    d.mappings = vec![
        mapping("Customer", "shop:customer", vec![]),
        mapping(
            "Order",
            "shop:order",
            vec![link("placed_by", "customer_id", "shop:customer")],
        ),
        mapping(
            "OrderLine",
            "shop:orderline",
            vec![link("line_of", "order_id", "shop:order")],
        ),
    ];
    for m in &mut d.metrics {
        m.status = DefinitionStatus::Published;
        m.time = timed("Order", "placed_at");
    }
    // revenue declares sku, yet Order to OrderLine fans out: declared is not answerable
    d.metrics[0].dimensions = vec!["region".into(), "sku".into()];
    let mut line_revenue = metric(
        "line_revenue",
        MetricExpr::Agg {
            func: AggFunc::Sum,
            arg: Box::new(prop("OrderLine", "line_amount")),
            filter: Some(Box::new(MetricExpr::Compare {
                op: aikoql_kernel::knowledge::metric::CmpOp::Eq,
                left: Box::new(prop("Order", "status")),
                right: Box::new(lit(Literal::Text("paid".into()))),
            })),
        },
        Aggregation::Additive,
    );
    line_revenue.grain = vec![SemanticRef::Class("OrderLine".into())];
    line_revenue.dimensions = vec!["sku".into(), "region".into()];
    line_revenue.status = DefinitionStatus::Published;
    line_revenue.time = timed("Order", "placed_at");
    d.metrics.push(line_revenue);
    assert!(
        found(&d)
            .iter()
            .all(|(c, s, _)| s != "metrics" || c.starts_with("ONT-W")),
        "{:?}",
        found(&d)
    );
    d
}
