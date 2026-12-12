//! The metric type checker: every expression has a type, units and currencies never mix without a
//! conversion, floats come only from float properties or an explicit cast, decimals stay within 38
//! digits, nulls and division by zero are explicit, and only approved functions run.

mod ontology_shop;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, CmpOp, Kind, Literal, SemType};
use aikoql_kernel::{MetricExpr, OnEmpty, OntologyDef, TimeSemantics};
use ontology_shop::*;

fn bin(op: ArithOp, l: MetricExpr, r: MetricExpr) -> MetricExpr {
    MetricExpr::Arith {
        op,
        left: Box::new(l),
        right: Box::new(r),
    }
}

fn cmp(op: CmpOp, l: MetricExpr, r: MetricExpr) -> MetricExpr {
    MetricExpr::Compare {
        op,
        left: Box::new(l),
        right: Box::new(r),
    }
}

fn call(function: &str, args: Vec<MetricExpr>) -> MetricExpr {
    MetricExpr::Call {
        function: function.into(),
        args,
    }
}

fn text(s: &str) -> MetricExpr {
    lit(Literal::Text(s.into()))
}

fn tagged(value: Literal, unit: Option<&str>, currency: Option<&str>) -> MetricExpr {
    MetricExpr::Literal {
        value,
        unit: unit.map(Into::into),
        currency: currency.map(Into::into),
    }
}

/// The shop with extra Order properties: a USD price, a weight in grams, a float score, a JSON
/// blob, and wide decimals.
fn shop2() -> OntologyDef {
    let mut def = shop();
    let props = [
        ("price_usd", "Float"),
        ("weight", "Int"),
        ("score", "Float"),
        ("blob", "Json"),
        ("wide_a", "Float"),
        ("wide_b", "Float"),
    ];
    for (p, ty) in props {
        def.classes
            .get_mut("Order")
            .unwrap()
            .properties
            .push(p.into());
        def.property_defs.insert(
            p.into(),
            aikoql_kernel::knowledge::ontology::PropertyDef {
                name: p.into(),
                value_type: ty.into(),
                nullable: true,
                ..Default::default()
            },
        );
    }
    let pd = |d: &mut OntologyDef, p: &str| d.property_defs.get_mut(p).unwrap().clone();
    let mut price = pd(&mut def, "price_usd");
    price.currency = Some("USD".into());
    price.decimal = Some((10, 2));
    def.property_defs.insert("price_usd".into(), price);
    def.property_defs.get_mut("weight").unwrap().unit = Some("g".into());
    def.property_defs.get_mut("quantity").unwrap().unit = Some("pcs".into());
    def.property_defs.get_mut("wide_a").unwrap().decimal = Some((30, 20));
    def.property_defs.get_mut("wide_b").unwrap().decimal = Some((20, 20));
    def
}

/// The shop2 ontology with one more metric holding `e`, and that metric's codes.
fn check(e: MetricExpr) -> (OntologyDef, Vec<String>) {
    let mut def = shop2();
    def.metrics
        .push(metric("probe", e, aikoql_kernel::Aggregation::NonAdditive));
    let i = def.metrics.len() - 1;
    let codes = found(&def)
        .into_iter()
        .filter(|(_, s, item)| s == "metrics" && *item == Some(i))
        .map(|(c, _, _)| c)
        .collect();
    (def, codes)
}

fn codes(e: MetricExpr) -> Vec<String> {
    check(e).1
}

fn ty(e: MetricExpr) -> SemType {
    let (def, codes) = check(e);
    assert_eq!(codes, Vec::<String>::new());
    def.metric_types().remove("probe").expect("typed")
}

fn sum(p: &str) -> MetricExpr {
    agg(AggFunc::Sum, prop("Order", p))
}

#[test]
fn the_shop_metrics_have_types() {
    let t = shop2().metric_types();
    assert_eq!(
        t["revenue"],
        SemType {
            kind: Kind::Decimal {
                precision: 38,
                scale: 2
            },
            unit: None,
            currency: Some("EUR".into()),
            currency_property: None,
            nullable: true,
        }
    );
    assert_eq!(t["order_count"].kind, Kind::Int);
    assert!(!t["order_count"].nullable, "a count of nothing is zero");
    // revenue / order count: a currency per order, a decimal, null when no order exists
    assert!(
        matches!(t["aov"].kind, Kind::Decimal { .. }),
        "{:?}",
        t["aov"]
    );
    assert_eq!(t["aov"].currency.as_deref(), Some("EUR"));
    assert!(t["aov"].nullable);
}

#[test]
fn mixing_currencies_without_conversion_rejected() {
    assert!(
        codes(bin(ArithOp::Add, sum("amount"), sum("price_usd"))).contains(&"ONT-TYPE-003".into())
    );
    let five_usd = tagged(Literal::Int(5), None, Some("USD"));
    assert!(codes(bin(ArithOp::Sub, sum("amount"), five_usd)).contains(&"ONT-TYPE-003".into()));
    // a ratio of two amounts in one currency is a plain number
    let r = ty(bin(ArithOp::Div, sum("amount"), sum("amount")));
    assert_eq!(r.currency, None);
    // dividing by an amount leaves an inverse currency, which is not a type
    let per = bin(ArithOp::Div, lit(Literal::Int(1)), sum("amount"));
    assert!(codes(per).contains(&"ONT-TYPE-003".into()));
}

#[test]
fn mixing_units_rejected() {
    assert!(
        codes(bin(ArithOp::Add, sum("quantity"), sum("weight"))).contains(&"ONT-TYPE-002".into())
    );
    assert!(codes(cmp(
        CmpOp::Gt,
        sum("quantity"),
        tagged(Literal::Int(3), Some("kg"), None)
    ))
    .contains(&"ONT-TYPE-002".into()));
    assert!(
        codes(bin(ArithOp::Mul, sum("quantity"), sum("weight"))).contains(&"ONT-TYPE-002".into())
    );
    // a unit times a plain number keeps the unit
    let t = ty(bin(ArithOp::Mul, sum("weight"), lit(Literal::Int(2))));
    assert_eq!(t.unit.as_deref(), Some("g"));
    // a declared metric unit must be the unit the expression gives
    let mut def = shop2();
    def.metrics.push(metric(
        "w",
        sum("weight"),
        aikoql_kernel::Aggregation::Additive,
    ));
    def.metrics.last_mut().unwrap().unit = Some("kg".into());
    assert!(found(&def).contains(&("ONT-TYPE-002".into(), "metrics".into(), Some(3))));
}

#[test]
fn float_only_from_explicit_cast() {
    assert!(codes(bin(ArithOp::Add, sum("score"), lit(Literal::Int(1))))
        .contains(&"ONT-TYPE-004".into()));
    assert!(codes(cmp(CmpOp::Gt, sum("score"), sum("quantity"))).contains(&"ONT-TYPE-004".into()));
    let cast = call("cast", vec![sum("score"), text("decimal(12,4)")]);
    let t = ty(bin(ArithOp::Add, cast, lit(Literal::Int(1))));
    assert!(matches!(t.kind, Kind::Decimal { .. }), "{t:?}");
    // integer division gives a decimal, never a float
    let t = ty(bin(ArithOp::Div, sum("quantity"), lit(Literal::Int(2))));
    assert!(matches!(t.kind, Kind::Decimal { .. }), "{t:?}");
    let t = ty(call("cast", vec![sum("quantity"), text("float")]));
    assert_eq!(t.kind, Kind::Float);
}

#[test]
fn decimal_precision_and_scale_bounded() {
    // precision is capped at 38 (a larger value fails when it is computed), but a product's
    // scale is exact: 20 + 20 places cannot be held
    let wide = bin(ArithOp::Mul, sum("wide_a"), sum("wide_b"));
    assert!(codes(wide).contains(&"ONT-TYPE-005".into()));
    let t = ty(bin(ArithOp::Mul, sum("amount"), lit(Literal::Int(2))));
    assert_eq!(
        t.kind,
        Kind::Decimal {
            precision: 38,
            scale: 2
        }
    );
    let forty = format!("{}.1", "9".repeat(38));
    assert!(codes(bin(
        ArithOp::Add,
        sum("amount"),
        lit(Literal::Decimal(forty))
    ))
    .contains(&"ONT-TYPE-005".into()));
    for spec in ["decimal(39,2)", "decimal(5,6)", "decimal(0,0)"] {
        assert!(
            codes(call("cast", vec![sum("amount"), text(spec)])).contains(&"ONT-TYPE-005".into()),
            "{spec}"
        );
    }
    let t = ty(bin(
        ArithOp::Add,
        sum("amount"),
        tagged(Literal::Decimal("0.125".into()), None, Some("EUR")),
    ));
    assert_eq!(
        t.kind,
        Kind::Decimal {
            precision: 38,
            scale: 3
        }
    );
}

#[test]
fn null_arithmetic_is_nullable() {
    let t = ty(bin(
        ArithOp::Add,
        agg(AggFunc::Count, prop("Order", "status")),
        lit(Literal::Null),
    ));
    assert!(t.nullable && t.kind == Kind::Int, "{t:?}");
    let t = ty(agg(AggFunc::Count, prop("Order", "status")));
    assert!(!t.nullable);
    let mut def = shop2();
    let mut m = metric(
        "latest",
        agg(AggFunc::Max, prop("Order", "placed_at")),
        aikoql_kernel::Aggregation::NonAdditive,
    );
    m.on_empty = Some(OnEmpty::Null);
    def.metrics.push(m);
    let t = def.metric_types().remove("latest").expect("typed");
    assert!(t.nullable && t.kind == Kind::Timestamp);
}

#[test]
fn only_a_number_can_return_zero_when_nothing_contributes() {
    // a latest order time has no zero; COUNT does
    let latest = agg(AggFunc::Max, prop("Order", "placed_at"));
    assert_eq!(codes(latest.clone()), vec!["ONT-TYPE-011".to_string()]);
    assert_eq!(
        codes(agg(AggFunc::Max, prop("Order", "status"))),
        vec!["ONT-TYPE-011".to_string()]
    );
    assert_eq!(
        codes(agg(AggFunc::Count, prop("Order", "placed_at"))),
        Vec::<String>::new()
    );
    let mut def = shop2();
    let mut m = metric("latest", latest, aikoql_kernel::Aggregation::NonAdditive);
    m.on_empty = Some(OnEmpty::Null);
    def.metrics.push(m);
    assert!(def.metric_types().contains_key("latest"));
    let code = aikoql_kernel::knowledge::diagnostics::Diagnostic::lookup("ONT-TYPE-011")
        .expect("documented");
    assert!(code.summary.contains("zero"));
}

#[test]
fn static_division_by_zero_warns() {
    for zero in [Literal::Int(0), Literal::Decimal("0.00".into())] {
        let (def, codes) = check(bin(ArithOp::Div, sum("quantity"), lit(zero)));
        assert_eq!(codes, vec!["ONT-METRIC-002".to_string()]);
        let t = def.metric_types().remove("probe").unwrap();
        assert!(t.nullable, "division by zero gives null");
        // a warning does not refuse the save
        OntologyDef::from_property_map(&def.to_property_map()).expect("saved with a warning");
    }
    assert_eq!(
        codes(bin(ArithOp::Div, sum("quantity"), lit(Literal::Int(4)))),
        Vec::<String>::new()
    );
}

#[test]
fn unknown_function_rejected() {
    for e in [
        call("exec", vec![sum("amount")]),
        call("CAST", vec![sum("amount"), text("int")]),
        call("cast", vec![sum("amount")]),
        call("cast", vec![sum("amount"), sum("amount")]),
        call("cast", vec![sum("amount"), text("money")]),
        call("time_bucket", vec![]),
        call("convert_currency", vec![sum("amount")]),
    ] {
        assert!(codes(e.clone()).contains(&"ONT-TYPE-006".into()), "{e:?}");
    }
}

#[test]
fn currency_conversion_needs_a_declared_rate_table() {
    let convert = |table: &str, code: &str, amount: MetricExpr| {
        call("convert_currency", vec![amount, text(code), text(table)])
    };
    assert!(codes(convert("FxRate", "USD", sum("amount"))).contains(&"ONT-TYPE-007".into()));
    let mut def = shop2();
    class(
        &mut def,
        "FxRate",
        &[
            ("from_currency", "Text"),
            ("to_currency", "Text"),
            ("rate", "Float"),
        ],
    );
    def.metrics.push(metric(
        "probe",
        bin(
            ArithOp::Add,
            convert("FxRate", "USD", sum("amount")),
            sum("price_usd"),
        ),
        aikoql_kernel::Aggregation::NonAdditive,
    ));
    assert_eq!(found(&def), vec![]);
    let t = def.metric_types().remove("probe").unwrap();
    assert_eq!(t.currency.as_deref(), Some("USD"));
    assert!(t.nullable, "a missing rate gives null");
    for bad in [
        convert("FxRate", "usd", sum("amount")),
        convert("Order", "USD", sum("amount")),
        convert("FxRate", "USD", sum("quantity")),
    ] {
        let mut d = def.clone();
        d.metrics.last_mut().unwrap().expression = bad.clone();
        assert!(
            found(&d).contains(&("ONT-TYPE-007".into(), "metrics".into(), Some(3))),
            "{bad:?}: {:?}",
            found(&d)
        );
    }
}

#[test]
fn time_bucket_needs_timestamp_tz() {
    let bucket = |grain: &str, p: &str| call("time_bucket", vec![text(grain), prop("Order", p)]);
    let with_time = |e: MetricExpr, tz: &str, on: &str| {
        let mut def = shop2();
        let mut m = metric("probe", e, aikoql_kernel::Aggregation::NonAdditive);
        m.time = Some(TimeSemantics {
            time: pref("Order", on),
            timezone: tz.into(),
        });
        m.on_empty = Some(OnEmpty::Null);
        def.metrics.push(m);
        found(&def)
    };
    let by_month = agg(AggFunc::Max, bucket("month", "placed_at"));
    for tz in [
        "UTC",
        "Europe/Berlin",
        "America/Argentina/Buenos_Aires",
        "+05:30",
        "-08:00",
    ] {
        assert_eq!(with_time(by_month.clone(), tz, "placed_at"), vec![], "{tz}");
    }
    let tz_err = ("ONT-TYPE-008".to_string(), "metrics".to_string(), Some(3));
    for tz in ["", "Mars Base", "+25:00", "Europe/", "../etc/passwd"] {
        assert!(
            with_time(by_month.clone(), tz, "placed_at").contains(&tz_err),
            "{tz}"
        );
    }
    // the time property itself must be a timestamp
    assert!(with_time(by_month.clone(), "UTC", "status").contains(&tz_err));
    // no time zone declared: a bucket would silently use the server's
    assert!(codes(by_month).contains(&"ONT-TYPE-008".into()));
    assert!(with_time(
        agg(AggFunc::Max, bucket("month", "status")),
        "UTC",
        "placed_at"
    )
    .contains(&tz_err));
    assert!(with_time(
        agg(AggFunc::Max, bucket("fortnight", "placed_at")),
        "UTC",
        "placed_at"
    )
    .contains(&tz_err));
}

#[test]
fn compare_type_mismatch_rejected() {
    let filtered = |f: MetricExpr| {
        let mut def = shop2();
        def.metrics[0].filters = vec![f];
        found(&def)
    };
    let at = |code: &str| (code.to_string(), "metrics".to_string(), Some(0));
    assert!(filtered(cmp(
        CmpOp::Eq,
        prop("Order", "status"),
        lit(Literal::Int(7))
    ))
    .contains(&at("ONT-TYPE-001")));
    assert!(filtered(cmp(
        CmpOp::Lt,
        prop("Order", "placed_at"),
        lit(Literal::Date("2026-01-01".into()))
    ))
    .contains(&at("ONT-TYPE-001")));
    assert!(filtered(prop("Order", "quantity")).contains(&at("ONT-TYPE-009")));
    assert!(filtered(MetricExpr::And(vec![lit(Literal::Int(1))])).contains(&at("ONT-TYPE-009")));
    assert_eq!(
        filtered(MetricExpr::And(vec![
            cmp(CmpOp::Eq, prop("Order", "status"), text("paid")),
            MetricExpr::Not(Box::new(cmp(
                CmpOp::Ge,
                prop("Order", "placed_at"),
                lit(Literal::Timestamp("2026-01-01T00:00:00Z".into()))
            ))),
        ])),
        vec![]
    );
    let branches = MetricExpr::If {
        cond: Box::new(cmp(CmpOp::Eq, prop("Order", "status"), text("paid"))),
        then: Box::new(prop("Order", "quantity")),
        otherwise: Box::new(text("none")),
    };
    assert!(codes(agg(AggFunc::Sum, branches)).contains(&"ONT-TYPE-001".into()));
    assert!(codes(sum("status")).contains(&"ONT-TYPE-001".into()));
    assert!(codes(agg(AggFunc::Count, prop("Order", "blob"))).contains(&"ONT-TYPE-001".into()));
    assert!(codes(sum("amount")).is_empty());
    let text_with_currency = agg(
        AggFunc::Count,
        tagged(Literal::Text("x".into()), None, Some("EUR")),
    );
    assert!(codes(text_with_currency).contains(&"ONT-TYPE-001".into()));
}

#[test]
fn aggregates_do_not_nest_and_rows_do_not_escape() {
    assert!(codes(agg(AggFunc::Sum, sum("amount"))).contains(&"ONT-TYPE-010".into()));
    // a bare property is a value per row, not a metric
    assert!(codes(prop("Order", "amount")).contains(&"ONT-TYPE-010".into()));
    assert!(
        codes(bin(ArithOp::Add, sum("amount"), prop("Order", "amount")))
            .contains(&"ONT-TYPE-010".into())
    );
    let mut def = shop2();
    def.metrics[0].filters = vec![cmp(CmpOp::Gt, sum("amount"), lit(Literal::Int(0)))];
    assert!(found(&def).contains(&("ONT-TYPE-010".into(), "metrics".into(), Some(0))));
    // a conditional inside an aggregate is a row value, which is fine
    let paid_only = MetricExpr::If {
        cond: Box::new(cmp(CmpOp::Eq, prop("Order", "status"), text("paid"))),
        then: Box::new(prop("Order", "amount")),
        otherwise: Box::new(lit(Literal::Null)),
    };
    assert_eq!(codes(agg(AggFunc::Sum, paid_only)), Vec::<String>::new());
}
