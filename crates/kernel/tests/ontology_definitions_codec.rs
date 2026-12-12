//! Terms, metrics, dimensions, rules and constraints are stored as top-level sections of an
//! ontology and decode exactly: what is written reads back the same, an empty section is not
//! written, and anything malformed is refused with a stable code that never repeats a stored value.

use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, CmpOp, Literal, MAX_EXPR_DEPTH};
use aikoql_kernel::knowledge::ontology::PropertyDef;
use aikoql_kernel::kom::{PropertyMap, Value};
use aikoql_kernel::{
    Aggregation, ClassDef, ConstraintCheck, ConstraintDef, ConstraintSeverity, DefinitionStatus,
    DimensionDef, DimensionLevel, MetricDef, MetricExpr, OnEmpty, OntologyDef, PeriodValue,
    RuleDef, SemanticRef, TermAlias, TermDef, TimeSemantics,
};
use proptest::prelude::*;
use std::collections::BTreeMap;

const CANARY: &str = "CANARY-9f3e";
const SECTIONS: [&str; 5] = ["terms", "metrics", "dimensions", "rules", "constraints"];

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn m(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn base() -> OntologyDef {
    let mut def = OntologyDef {
        namespace: "shop".into(),
        version: "1".into(),
        ..Default::default()
    };
    def.classes.insert(
        "Order".into(),
        ClassDef {
            name: "Order".into(),
            properties: vec!["amount".into()],
            ..Default::default()
        },
    );
    def.property_defs.insert(
        "amount".into(),
        PropertyDef {
            name: "amount".into(),
            value_type: "Float".into(),
            ..Default::default()
        },
    );
    def
}

fn prop(class: &str, property: &str) -> MetricExpr {
    MetricExpr::Property {
        class: class.into(),
        property: property.into(),
    }
}

fn revenue() -> MetricDef {
    MetricDef {
        id: "revenue".into(),
        name: "Revenue".into(),
        aliases: vec![],
        description: None,
        expression: MetricExpr::Agg {
            func: AggFunc::Sum,
            arg: Box::new(prop("Order", "amount")),
            filter: None,
        },
        grain: vec![SemanticRef::Class("Order".into())],
        dimensions: vec![],
        filters: vec![],
        unit: None,
        aggregation: Some(Aggregation::Additive),
        time: None,
        on_empty: Some(OnEmpty::Zero),
        evidence_refs: vec![],
        certification: None,
        status: DefinitionStatus::Draft,
    }
}

/// The stored ontology with `section` holding `items`.
fn stored_with(section: &str, items: Value) -> PropertyMap {
    let mut p = base().to_property_map();
    p.insert(section.into(), items);
    p
}

fn refused(p: &PropertyMap) -> String {
    match OntologyDef::decode(p) {
        Ok(_) => "accepted".into(),
        Err(e) => e.to_string(),
    }
}

// ---- strategies ------------------------------------------------------------------------------

fn ident() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,8}"
}

fn words() -> impl Strategy<Value = String> {
    "[A-Za-z ]{1,12}"
}

fn status() -> impl Strategy<Value = DefinitionStatus> {
    prop_oneof![
        Just(DefinitionStatus::Discovered),
        Just(DefinitionStatus::Draft),
        Just(DefinitionStatus::ReviewRequired),
        Just(DefinitionStatus::Approved),
        Just(DefinitionStatus::Certified),
        Just(DefinitionStatus::Published),
        Just(DefinitionStatus::Deprecated),
    ]
}

fn sref() -> impl Strategy<Value = SemanticRef> {
    prop_oneof![
        ident().prop_map(SemanticRef::Class),
        (ident(), ident()).prop_map(|(class, property)| SemanticRef::Property { class, property }),
        (ident(), proptest::option::of(ident()))
            .prop_map(|(name, domain)| SemanticRef::Relationship { name, domain }),
        ident().prop_map(SemanticRef::Metric),
        ident().prop_map(SemanticRef::Dimension),
    ]
}

fn alias() -> impl Strategy<Value = TermAlias> {
    (
        words(),
        proptest::option::of("[a-z]{2}"),
        any::<bool>(),
        proptest::option::of(ident()),
    )
        .prop_map(|(text, locale, preferred, source)| TermAlias {
            text,
            locale,
            preferred,
            source,
        })
}

fn literal() -> impl Strategy<Value = Literal> {
    prop_oneof![
        Just(Literal::Null),
        any::<bool>().prop_map(Literal::Bool),
        any::<i64>().prop_map(Literal::Int),
        ("-?[1-9][0-9]{0,6}", "[0-9]{1,4}").prop_map(|(i, f)| Literal::Decimal(format!("{i}.{f}"))),
        words().prop_map(Literal::Text),
        (2000u32..2100, 1u32..=12, 1u32..=28)
            .prop_map(|(y, mo, d)| Literal::Date(format!("{y:04}-{mo:02}-{d:02}"))),
        (2000u32..2100, 1u32..=12, 1u32..=28, 0u32..24).prop_map(|(y, mo, d, h)| {
            Literal::Timestamp(format!("{y:04}-{mo:02}-{d:02}T{h:02}:30:00Z"))
        }),
    ]
}

fn expr() -> impl Strategy<Value = MetricExpr> {
    let leaf = prop_oneof![
        (ident(), ident()).prop_map(|(c, p)| prop(&c, &p)),
        (
            literal(),
            proptest::option::of("[a-z]{1,3}"),
            proptest::option::of("[A-Z]{3}")
        )
            .prop_map(|(value, unit, currency)| MetricExpr::Literal {
                value,
                unit,
                currency
            }),
        ident().prop_map(MetricExpr::Metric),
    ];
    leaf.prop_recursive(5, 48, 4, |inner| {
        let arith = prop_oneof![
            Just(ArithOp::Add),
            Just(ArithOp::Sub),
            Just(ArithOp::Mul),
            Just(ArithOp::Div)
        ];
        let cmp = prop_oneof![
            Just(CmpOp::Eq),
            Just(CmpOp::Ne),
            Just(CmpOp::Lt),
            Just(CmpOp::Le),
            Just(CmpOp::Gt),
            Just(CmpOp::Ge)
        ];
        let agg = prop_oneof![
            Just(AggFunc::Sum),
            Just(AggFunc::Count),
            Just(AggFunc::CountDistinct),
            Just(AggFunc::Min),
            Just(AggFunc::Max),
            Just(AggFunc::Avg)
        ];
        prop_oneof![
            (arith, inner.clone(), inner.clone()).prop_map(|(op, l, r)| MetricExpr::Arith {
                op,
                left: Box::new(l),
                right: Box::new(r)
            }),
            (cmp, inner.clone(), inner.clone()).prop_map(|(op, l, r)| MetricExpr::Compare {
                op,
                left: Box::new(l),
                right: Box::new(r)
            }),
            proptest::collection::vec(inner.clone(), 1..4).prop_map(MetricExpr::And),
            proptest::collection::vec(inner.clone(), 1..4).prop_map(MetricExpr::Or),
            inner.clone().prop_map(|e| MetricExpr::Not(Box::new(e))),
            (inner.clone(), inner.clone(), inner.clone()).prop_map(|(c, a, b)| MetricExpr::If {
                cond: Box::new(c),
                then: Box::new(a),
                otherwise: Box::new(b)
            }),
            (agg, inner.clone(), proptest::option::of(inner.clone())).prop_map(|(func, a, f)| {
                MetricExpr::Agg {
                    func,
                    arg: Box::new(a),
                    filter: f.map(Box::new),
                }
            }),
            (ident(), proptest::collection::vec(inner, 0..3))
                .prop_map(|(function, args)| MetricExpr::Call { function, args }),
        ]
    })
}

fn term() -> impl Strategy<Value = TermDef> {
    (
        ident(),
        words(),
        proptest::collection::vec(alias(), 0..3),
        proptest::option::of(words()),
        sref(),
        proptest::option::of("[a-z]{2}"),
        proptest::option::of(ident()),
        proptest::collection::vec(ident(), 0..2),
        status(),
    )
        .prop_map(
            |(
                id,
                label,
                aliases,
                description,
                refers_to,
                locale,
                domain,
                evidence_refs,
                status,
            )| {
                TermDef {
                    id,
                    label,
                    aliases,
                    description,
                    refers_to,
                    locale,
                    domain,
                    evidence_refs,
                    status,
                }
            },
        )
}

fn aggregation() -> impl Strategy<Value = Aggregation> {
    prop_oneof![
        Just(Aggregation::Additive),
        (
            proptest::collection::vec(ident(), 1..3),
            prop_oneof![
                Just(PeriodValue::LastInPeriod),
                Just(PeriodValue::CarryForward)
            ],
            sref(),
        )
            .prop_map(|(non_additive_over, period_value, entity)| {
                Aggregation::SemiAdditive {
                    non_additive_over,
                    period_value,
                    entity,
                }
            }),
        Just(Aggregation::NonAdditive),
        Just(Aggregation::Derived),
    ]
}

fn metric() -> impl Strategy<Value = MetricDef> {
    (
        (ident(), words(), proptest::collection::vec(alias(), 0..2)),
        (proptest::option::of(words()), expr()),
        (
            proptest::collection::vec(sref(), 0..3),
            proptest::collection::vec(ident(), 0..3),
            proptest::collection::vec(expr(), 0..2),
        ),
        (
            proptest::option::of("[a-z]{1,3}"),
            proptest::option::of(aggregation()),
            proptest::option::of((sref(), "UTC|Europe/Berlin|[+-]0[0-9]:00")),
            proptest::option::of(prop_oneof![Just(OnEmpty::Null), Just(OnEmpty::Zero)]),
        ),
        (
            proptest::collection::vec(ident(), 0..2),
            proptest::option::of(ident()),
            status(),
        ),
    )
        .prop_map(
            |(
                (id, name, aliases),
                (description, expression),
                (grain, dimensions, filters),
                (unit, aggregation, time, on_empty),
                (evidence_refs, certification, status),
            )| MetricDef {
                id,
                name,
                aliases,
                description,
                expression,
                grain,
                dimensions,
                filters,
                unit,
                aggregation,
                time: time.map(|(time, timezone)| TimeSemantics { time, timezone }),
                on_empty,
                evidence_refs,
                certification,
                status,
            },
        )
}

fn dimension() -> impl Strategy<Value = DimensionDef> {
    let level =
        (ident(), sref(), proptest::option::of(ident())).prop_map(|(name, property, parent)| {
            DimensionLevel {
                name,
                property,
                parent,
            }
        });
    (
        (ident(), words(), proptest::collection::vec(alias(), 0..2)),
        (proptest::option::of(words()), sref()),
        proptest::collection::vec(level, 0..3),
        proptest::option::of("[a-z]{1,3}"),
        proptest::collection::vec(ident(), 0..2),
        status(),
    )
        .prop_map(
            |(
                (id, name, aliases),
                (description, property),
                levels,
                unit,
                evidence_refs,
                status,
            )| {
                DimensionDef {
                    id,
                    name,
                    aliases,
                    description,
                    property,
                    levels,
                    unit,
                    evidence_refs,
                    status,
                }
            },
        )
}

fn rule() -> impl Strategy<Value = RuleDef> {
    (
        ident(),
        words(),
        words(),
        sref(),
        proptest::collection::vec(ident(), 0..3),
        status(),
    )
        .prop_map(
            |(id, name, statement, applies_to, constraints, status)| RuleDef {
                id,
                name,
                statement,
                applies_to,
                constraints,
                status,
            },
        )
}

fn constraint() -> impl Strategy<Value = ConstraintDef> {
    let check = prop_oneof![
        (sref(), proptest::collection::vec(words(), 1..4))
            .prop_map(|(property, values)| ConstraintCheck::AllowedValues { property, values }),
        sref().prop_map(|property| ConstraintCheck::Required { property }),
        (
            sref(),
            proptest::option::of("-?[0-9]{1,4}"),
            proptest::option::of("[0-9]{1,4}(\\.[0-9]{1,2})?")
        )
            .prop_map(|(property, min, max)| ConstraintCheck::Range { property, min, max }),
        (ident(), proptest::collection::vec(ident(), 1..3))
            .prop_map(|(class, properties)| ConstraintCheck::Unique { class, properties }),
        (sref(), any::<u32>())
            .prop_map(|(relationship, max)| ConstraintCheck::MaxCardinality { relationship, max }),
        ident().prop_map(|class| ConstraintCheck::RequiresMapping { class }),
    ];
    (
        ident(),
        check,
        prop_oneof![
            Just(ConstraintSeverity::Error),
            Just(ConstraintSeverity::Warning)
        ],
        status(),
    )
        .prop_map(|(id, check, severity, status)| ConstraintDef {
            id,
            check,
            severity,
            status,
        })
}

fn sections() -> impl Strategy<Value = OntologyDef> {
    (
        proptest::collection::vec(term(), 0..3),
        proptest::collection::vec(metric(), 0..3),
        proptest::collection::vec(dimension(), 0..3),
        proptest::collection::vec(rule(), 0..3),
        proptest::collection::vec(constraint(), 0..3),
    )
        .prop_map(
            |(terms, metrics, dimensions, rules, constraints)| OntologyDef {
                terms,
                metrics,
                dimensions,
                rules,
                constraints,
                ..base()
            },
        )
}

#[test]
fn new_sections_round_trip() {
    // proptest's recursive strategies need more than a Windows debug test thread's 2 MiB stack
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(|| {
            let config = ProptestConfig {
                cases: 256,
                // replays and records the saved cases beside this file, as `proptest!` does
                source_file: Some(file!()),
                ..ProptestConfig::default()
            };
            proptest::test_runner::TestRunner::new(config)
                .run(&sections(), |def| {
                    let stored = def.to_property_map();
                    let back = OntologyDef::decode(&stored).expect("decodes");
                    prop_assert_eq!(&back, &def);
                    prop_assert_eq!(back.to_property_map(), stored);
                    prop_assert!(back.extra.is_empty(), "every new section is a known key");
                    Ok(())
                })
                .unwrap();
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn empty_sections_are_not_written() {
    let stored = base().to_property_map();
    for s in SECTIONS {
        assert!(!stored.contains_key(s), "{s} written while empty");
    }
    let mut def = base();
    def.metrics.push(revenue());
    let stored = def.to_property_map();
    assert!(stored.contains_key("metrics"));
    for s in ["terms", "dimensions", "rules", "constraints"] {
        assert!(!stored.contains_key(s), "{s} written while empty");
    }
}

#[test]
fn property_types_round_trip() {
    let mut def = base();
    let pd = def.property_defs.get_mut("amount").unwrap();
    pd.value_type = "Float".into();
    pd.currency = Some("EUR".into());
    pd.decimal = Some((12, 2));
    def.property_defs.insert(
        "weight".into(),
        PropertyDef {
            name: "weight".into(),
            value_type: "Int".into(),
            unit: Some("g".into()),
            ..Default::default()
        },
    );
    let stored = def.to_property_map();
    let back = OntologyDef::decode(&stored).unwrap();
    assert_eq!(back, def);
    assert_eq!(back.to_property_map(), stored);
}

/// Each malformed stored item, with the section it sits in.
fn malformed() -> Vec<(&'static str, Value)> {
    let ok_metric = || {
        let mut def = base();
        def.metrics.push(revenue());
        match def.to_property_map().remove("metrics").unwrap() {
            Value::List(mut l) => match l.remove(0) {
                Value::Map(mm) => mm,
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
    };
    let metric_with = |k: &str, v: Value| {
        let mut mm = ok_metric();
        mm.insert(k.into(), v);
        Value::List(vec![Value::Map(mm)])
    };
    let lit = |ty: &str, v: Value| m(vec![("op", t("literal")), ("type", t(ty)), ("value", v)]);
    let sum_of = |e: Value| m(vec![("op", t("sum")), ("arg", e)]);
    vec![
        ("metrics", t(CANARY)),
        ("metrics", Value::List(vec![t(CANARY)])),
        ("metrics", metric_with("name", Value::Int(7))),
        ("metrics", metric_with("status", t(CANARY))),
        ("metrics", metric_with("on_empty", t(CANARY))),
        (
            "metrics",
            metric_with("aggregation", m(vec![("class", t(CANARY))])),
        ),
        ("metrics", metric_with(CANARY, t(CANARY))),
        (
            "metrics",
            metric_with("grain", Value::List(vec![m(vec![("kind", t(CANARY))])])),
        ),
        (
            "metrics",
            metric_with("expression", m(vec![("op", t(CANARY))])),
        ),
        (
            "metrics",
            metric_with("expression", sum_of(lit("decimal", t(CANARY)))),
        ),
        (
            "metrics",
            metric_with("expression", sum_of(lit("date", t(CANARY)))),
        ),
        (
            "metrics",
            metric_with("expression", sum_of(lit("timestamp", t(CANARY)))),
        ),
        (
            "metrics",
            metric_with("expression", sum_of(lit("int", t(CANARY)))),
        ),
        (
            "metrics",
            metric_with("expression", sum_of(lit(CANARY, t(CANARY)))),
        ),
        (
            "metrics",
            metric_with(
                "expression",
                sum_of(m(vec![("op", t("property")), ("class", t(CANARY))])),
            ),
        ),
        (
            "metrics",
            metric_with("expression", m(vec![("op", t("and")), ("args", t(CANARY))])),
        ),
        (
            "terms",
            Value::List(vec![m(vec![
                ("id", t("t")),
                ("label", t("T")),
                ("refers_to", t(CANARY)),
                ("status", t("draft")),
            ])]),
        ),
        (
            "dimensions",
            Value::List(vec![m(vec![
                ("id", t("d")),
                ("name", t("D")),
                (
                    "property",
                    m(vec![("kind", t("class")), ("class", t("Order"))]),
                ),
                (
                    "levels",
                    Value::List(vec![m(vec![("name", Value::Bool(true))])]),
                ),
                ("status", t("draft")),
            ])]),
        ),
        (
            "rules",
            Value::List(vec![m(vec![
                ("id", t("r")),
                ("name", t("R")),
                (
                    "applies_to",
                    m(vec![("kind", t("class")), ("class", t("Order"))]),
                ),
                ("status", t("draft")),
            ])]),
        ),
        (
            "constraints",
            Value::List(vec![m(vec![
                ("id", t("c")),
                ("check", m(vec![("kind", t(CANARY))])),
                ("severity", t("error")),
                ("status", t("draft")),
            ])]),
        ),
        (
            "constraints",
            Value::List(vec![m(vec![
                ("id", t("c")),
                (
                    "check",
                    m(vec![
                        ("kind", t("max_cardinality")),
                        (
                            "relationship",
                            m(vec![("kind", t("relationship")), ("name", t("owns"))]),
                        ),
                        ("max", Value::Int(-1)),
                    ]),
                ),
                ("severity", t(CANARY)),
                ("status", t("draft")),
            ])]),
        ),
        // a semi-additive metric names the row standing for each entity, and the entity
        (
            "metrics",
            metric_with(
                "aggregation",
                m(vec![
                    ("class", t("semi_additive")),
                    ("non_additive_over", Value::List(vec![t("time")])),
                    (
                        "entity",
                        m(vec![
                            ("kind", t("property")),
                            ("class", t("Order")),
                            ("property", t("amount")),
                        ]),
                    ),
                ]),
            ),
        ),
        (
            "metrics",
            metric_with(
                "aggregation",
                m(vec![
                    ("class", t("semi_additive")),
                    ("non_additive_over", Value::List(vec![t("time")])),
                    ("period_value", t(CANARY)),
                    (
                        "entity",
                        m(vec![
                            ("kind", t("property")),
                            ("class", t("Order")),
                            ("property", t("amount")),
                        ]),
                    ),
                ]),
            ),
        ),
        (
            "metrics",
            metric_with(
                "aggregation",
                m(vec![
                    ("class", t("semi_additive")),
                    ("non_additive_over", Value::List(vec![t("time")])),
                    ("period_value", t("carry_forward")),
                ]),
            ),
        ),
        (
            "metrics",
            metric_with(
                "aggregation",
                m(vec![
                    ("class", t("semi_additive")),
                    ("non_additive_over", Value::List(vec![t("time")])),
                    ("period_value", t("last_in_period")),
                    ("entity", t(CANARY)),
                ]),
            ),
        ),
        // the period value belongs to a semi-additive metric only
        (
            "metrics",
            metric_with(
                "aggregation",
                m(vec![
                    ("class", t("additive")),
                    ("period_value", t("last_in_period")),
                ]),
            ),
        ),
    ]
}

#[test]
fn malformed_section_is_refused_with_a_code_and_no_values() {
    for (i, (section, items)) in malformed().into_iter().enumerate() {
        let msg = refused(&stored_with(section, items));
        assert!(
            msg.contains("ONT-STRUCT-003") && msg.contains(section),
            "case {i}: {msg}"
        );
        assert!(
            !msg.contains(CANARY),
            "case {i} echoed a stored value: {msg}"
        );
    }
}

#[test]
fn a_decimal_property_needs_both_precision_and_scale() {
    let mut p = base().to_property_map();
    let Some(Value::List(pds)) = p.get_mut("property_defs") else {
        panic!()
    };
    let Value::Map(pd) = &mut pds[0] else {
        panic!()
    };
    pd.insert("precision".into(), Value::Int(10));
    let msg = refused(&p);
    assert!(msg.contains("scale"), "{msg}");
}

fn nested_not(depth: usize) -> Value {
    let mut e = m(vec![
        ("op", t("literal")),
        ("type", t("bool")),
        ("value", Value::Bool(true)),
    ]);
    for _ in 1..depth {
        e = m(vec![("op", t("not")), ("arg", e)]);
    }
    e
}

#[test]
fn expr_depth_and_node_count_are_capped_before_recursion() {
    let with_expr = |e: Value| {
        let mut def = base();
        def.metrics.push(revenue());
        let mut p = def.to_property_map();
        let Some(Value::List(ms)) = p.get_mut("metrics") else {
            panic!()
        };
        let Value::Map(mm) = &mut ms[0] else { panic!() };
        mm.insert("filters".into(), Value::List(vec![e]));
        p
    };
    assert_eq!(refused(&with_expr(nested_not(MAX_EXPR_DEPTH))), "accepted");
    let msg = refused(&with_expr(nested_not(MAX_EXPR_DEPTH + 1)));
    assert!(msg.contains("ONT-STRUCT-004"), "{msg}");
    // far past the cap: refused at the cap, not by exhausting the stack
    let deep = with_expr(nested_not(2_000));
    let msg = refused(&deep);
    // dropping the test's own 2,000-deep value recurses past a Windows test thread's stack
    std::mem::forget(deep);
    assert!(msg.contains("ONT-STRUCT-004"), "{msg}");
    let wide = m(vec![
        ("op", t("and")),
        (
            "args",
            Value::List(vec![
                nested_not(1);
                aikoql_kernel::knowledge::metric::MAX_EXPR_NODES
            ]),
        ),
    ]);
    let msg = refused(&with_expr(wide));
    assert!(msg.contains("ONT-STRUCT-004"), "{msg}");
}

#[test]
fn every_new_section_is_a_known_key() {
    let mut def = base();
    def.metrics.push(revenue());
    let back = OntologyDef::decode(&def.to_property_map()).unwrap();
    assert!(back.extra.is_empty());
    let mut stored: BTreeMap<String, Value> = def.to_property_map();
    stored.insert("future_section".into(), Value::List(vec![]));
    let back = OntologyDef::decode(&stored).unwrap();
    assert_eq!(back.extra.get("future_section"), Some(&Value::List(vec![])));
}
