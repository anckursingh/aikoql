//! PR 10 C2 + C3: the metric evaluator. One group's rows in, one value out, of exactly the kind
//! the checker gave the metric. SQL three-valued logic; aggregates skip nulls; a runtime zero
//! divisor gives null and a warning (ADR-O-005); decimals stay exact; stored values are read by
//! their declared kind and anything else is refused, naming the property and kind, never the
//! value.

mod ontology_shop;

use aikoql_kernel::knowledge::decimal::Decimal;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, CmpOp, Literal};
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError, MetricRow, MetricValue};
use aikoql_kernel::{Aggregation, MetricExpr, OnEmpty, OntologyDef, PropertyMap, Value};
use ontology_shop::{agg, class, lit, metric, prop, shop};
use proptest::prelude::*;

// ---- fixture ----------------------------------------------------------------------------------

/// The shop, plus `Order.paid` (Bool), `Order.weight` (Float) and `Order.note` (Text).
fn def() -> OntologyDef {
    let mut d = shop();
    let order = d.classes.get_mut("Order").unwrap();
    for p in ["paid", "weight", "note", "flag"] {
        order.properties.push(p.into());
    }
    class(
        &mut d,
        "Tmp",
        &[
            ("paid", "Bool"),
            ("weight", "Float"),
            ("note", "Text"),
            ("flag", "Bool"),
        ],
    );
    d.classes.remove("Tmp");
    d
}

/// `def` with one more metric.
fn with(expression: MetricExpr) -> OntologyDef {
    let mut d = def();
    d.metrics
        .push(metric("m", expression, Aggregation::NonAdditive));
    d
}

fn row(props: &[(&str, Value)]) -> MetricRow {
    let mut order = PropertyMap::new();
    for (k, v) in props {
        order.insert(k.to_string(), v.clone());
    }
    MetricRow::from([("Order".to_string(), order)])
}

fn run(d: &OntologyDef, rows: &[MetricRow]) -> Result<MetricValue, EvalError> {
    evaluate(d, "m", rows, &EvalEnv::default()).map(|e| e.value)
}

/// One row and no filters, so `on_empty` never applies; null lets a text or date metric check.
fn one(expression: MetricExpr, props: &[(&str, Value)]) -> Result<MetricValue, EvalError> {
    let mut d = with(expression);
    d.metrics.last_mut().unwrap().on_empty = Some(OnEmpty::Null);
    run(&d, &[row(props)])
}

fn max(e: MetricExpr) -> MetricExpr {
    agg(AggFunc::Max, e)
}

fn shown(v: Result<MetricValue, EvalError>) -> String {
    match v {
        Ok(v) => v.to_string(),
        Err(e) => format!("error: {e:?}"),
    }
}

fn int(i: i64) -> MetricExpr {
    lit(Literal::Int(i))
}

/// A decimal literal in euros, the currency of `Order.amount`.
fn eur(s: &str) -> MetricExpr {
    MetricExpr::Literal {
        value: Literal::Decimal(s.into()),
        unit: None,
        currency: Some("EUR".into()),
    }
}

fn txt(s: &str) -> MetricExpr {
    lit(Literal::Text(s.into()))
}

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

fn iff(c: MetricExpr, a: MetricExpr, b: MetricExpr) -> MetricExpr {
    MetricExpr::If {
        cond: Box::new(c),
        then: Box::new(a),
        otherwise: Box::new(b),
    }
}

fn cast(e: MetricExpr, to: &str) -> MetricExpr {
    MetricExpr::Call {
        function: "cast".into(),
        args: vec![e, txt(to)],
    }
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

// ---- C2: scalar evaluation --------------------------------------------------------------------

#[test]
fn a_declared_decimal_sums_exactly_whatever_the_connector_stored() {
    // amount is decimal(12, 2), EUR. Postgres stores numeric as a Float up to 15 digits; the
    // shortest text of 0.1 is 0.1, so 0.1 + 0.2 is 0.30, not 0.30000000000000004
    let d = def();
    let rows = [
        row(&[("amount", Value::Float(0.1))]),
        row(&[("amount", Value::Float(0.2))]),
    ];
    let v = evaluate(&d, "revenue", &rows, &EvalEnv::default())
        .unwrap()
        .value;
    assert_eq!(v.to_string(), "0.30");
    // exact text (ClickHouse, Mongo Decimal128) and an Int are read exactly too
    let rows = [
        row(&[("amount", t("1234567890.25"))]),
        row(&[("amount", Value::Int(3))]),
    ];
    let v = evaluate(&d, "revenue", &rows, &EvalEnv::default())
        .unwrap()
        .value;
    assert_eq!(v.to_string(), "1234567893.25");
}

#[test]
fn a_stored_value_that_is_not_its_declared_kind_is_refused_by_name_never_by_value() {
    let d = def();
    for bad in [
        t("SECRET-12.5x"),
        t("1e3"),
        Value::List(vec![Value::Int(1)]),
        Value::Bytes(b"SECRET".to_vec()),
        Value::Bool(true),
        Value::Float(f64::NAN),
        Value::Float(f64::INFINITY),
    ] {
        let e = evaluate(
            &d,
            "revenue",
            &[row(&[("amount", bad.clone())])],
            &EvalEnv::default(),
        )
        .err()
        .unwrap_or_else(|| panic!("{bad:?} was read"));
        let text = format!("{e} {e:?}");
        assert!(text.contains("Order") && text.contains("amount"), "{text}");
        assert!(
            !text.contains("SECRET") && !text.contains("12.5"),
            "names a stored value: {text}"
        );
    }
    // past its declared precision: decimal(12, 2) holds at most 10 integer digits
    assert!(matches!(
        evaluate(
            &d,
            "revenue",
            &[row(&[("amount", t("12345678901.5"))])],
            &EvalEnv::default()
        ),
        Err(EvalError::Decode { .. })
    ));
}

#[test]
fn a_timestamp_needs_an_offset_and_compares_as_an_instant() {
    let before = cmp(
        CmpOp::Lt,
        prop("Order", "placed_at"),
        lit(Literal::Timestamp("2025-12-31T19:01:00Z".into())),
    );
    let flag = |placed: &str| {
        shown(one(
            agg(
                AggFunc::Count,
                iff(before.clone(), int(1), lit(Literal::Null)),
            ),
            &[("placed_at", t(placed))],
        ))
    };
    // 00:30 at +05:30 is 19:00Z the day before: earlier than 19:01Z
    assert_eq!(flag("2026-01-01T00:30:00+05:30"), "1");
    assert_eq!(flag("2025-12-31T19:01:00.000Z"), "0");
    assert_eq!(flag("2025-12-31T19:00:59.999999999Z"), "1");
    for bad in [
        "2026-01-01T00:30:00",
        "2026-01-01",
        "2026-01-01T23:59:60Z",
        "2026-02-30T00:00:00Z",
        "2026-01-01T24:00:00Z",
        "2026-01-01T00:00:00+24:00",
        "1767225600",
    ] {
        assert!(
            matches!(flag(bad).as_str(), s if s.contains("Decode")),
            "{bad} was read: {}",
            flag(bad)
        );
    }
}

#[test]
fn three_valued_logic_holds_for_every_combination() {
    // a WHEN that is null takes the ELSE branch; the result says which of true, false, null
    let b = |v: Option<bool>| v.map_or(Value::Null, Value::Bool);
    let which = |c: MetricExpr| {
        iff(
            c.clone(),
            int(1),
            iff(MetricExpr::Not(Box::new(c)), int(0), int(2)),
        )
    };
    let vals = [Some(true), Some(false), None];
    let code = |v: Option<bool>| match v {
        Some(true) => "1",
        Some(false) => "0",
        None => "2",
    };
    for x in vals {
        for y in vals {
            let and = match (x, y) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            let or = match (x, y) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            };
            let props = [("paid", b(x)), ("flag", b(y))];
            let (p, f) = (prop("Order", "paid"), prop("Order", "flag"));
            assert_eq!(
                shown(one(
                    max(which(MetricExpr::And(vec![p.clone(), f.clone()]))),
                    &props
                )),
                code(and),
                "{x:?} and {y:?}"
            );
            assert_eq!(
                shown(one(
                    max(which(MetricExpr::Or(vec![p.clone(), f.clone()]))),
                    &props
                )),
                code(or),
                "{x:?} or {y:?}"
            );
            let eq = match (x, y) {
                (Some(a), Some(b)) => Some(a == b),
                _ => None,
            };
            assert_eq!(
                shown(one(max(which(cmp(CmpOp::Eq, p, f))), &props)),
                code(eq),
                "{x:?} = {y:?}"
            );
        }
    }
}

#[test]
fn integer_arithmetic_that_overflows_is_an_error_not_a_wrap() {
    let q = || prop("Order", "quantity");
    for (e, v) in [
        (bin(ArithOp::Mul, q(), q()), i64::MAX),
        (bin(ArithOp::Add, q(), q()), i64::MAX),
        (bin(ArithOp::Sub, int(-2), q()), i64::MAX),
    ] {
        assert!(matches!(
            one(max(e), &[("quantity", Value::Int(v))]),
            Err(EvalError::Overflow)
        ));
    }
    // i64::MIN / -1 would panic; integer division is decimal division here
    let v = one(
        max(bin(ArithOp::Div, q(), int(-1))),
        &[("quantity", Value::Int(i64::MIN))],
    );
    assert_eq!(shown(v), "9223372036854775808.000000");
}

#[test]
fn a_zero_divisor_at_runtime_gives_null_and_a_warning() {
    let d = with(max(bin(
        ArithOp::Div,
        prop("Order", "amount"),
        prop("Order", "quantity"),
    )));
    let out = evaluate(
        &d,
        "m",
        &[row(&[("amount", t("5.00")), ("quantity", Value::Int(0))])],
        &EvalEnv::default(),
    )
    .unwrap();
    assert_eq!(out.value, MetricValue::Null);
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
}

#[test]
fn the_branches_of_a_case_take_the_scale_the_checker_gave_it() {
    let e = max(iff(
        cmp(CmpOp::Gt, prop("Order", "quantity"), int(1)),
        prop("Order", "amount"),
        eur("1.5"),
    ));
    assert_eq!(
        shown(one(
            e.clone(),
            &[("quantity", Value::Int(0)), ("amount", t("9.99"))]
        )),
        "1.50"
    );
    assert_eq!(
        shown(one(
            e,
            &[("quantity", Value::Int(2)), ("amount", t("9.99"))]
        )),
        "9.99"
    );
}

#[test]
fn a_cast_rounds_half_away_and_unreadable_text_is_null() {
    let a = || prop("Order", "amount");
    assert_eq!(
        shown(one(max(cast(a(), "int")), &[("amount", t("2.50"))])),
        "3"
    );
    assert_eq!(
        shown(one(max(cast(a(), "int")), &[("amount", t("-2.50"))])),
        "-3"
    );
    assert_eq!(
        shown(one(
            max(cast(a(), "decimal(4,1)")),
            &[("amount", t("12.35"))]
        )),
        "12.4"
    );
    assert!(matches!(
        one(max(cast(a(), "decimal(2,1)")), &[("amount", t("12.35"))]),
        Err(EvalError::Overflow)
    ));
    assert_eq!(
        shown(one(max(cast(a(), "text")), &[("amount", t("3.10"))])),
        "3.10"
    );
    assert_eq!(
        shown(one(
            max(cast(prop("Order", "note"), "int")),
            &[("note", t("abc"))]
        )),
        "null"
    );
    assert_eq!(
        shown(one(
            max(cast(prop("Order", "note"), "int")),
            &[("note", t("-42"))]
        )),
        "-42"
    );
    assert_eq!(
        shown(one(
            max(cast(prop("Order", "note"), "decimal(5,2)")),
            &[("note", t("1.005"))]
        )),
        "1.01"
    );
    assert_eq!(
        shown(one(
            max(cast(prop("Order", "weight"), "decimal(10,3)")),
            &[("weight", Value::Float(0.1))]
        )),
        "0.100"
    );
}

#[test]
fn a_float_operation_that_leaves_the_finite_range_is_an_error() {
    let w = || prop("Order", "weight");
    let e = max(bin(ArithOp::Mul, w(), w()));
    assert!(matches!(
        one(e, &[("weight", Value::Float(1e200))]),
        Err(EvalError::Overflow)
    ));
    // -0.0 is zero
    assert_eq!(shown(one(max(w()), &[("weight", Value::Float(-0.0))])), "0");
}

#[test]
fn a_metric_reference_and_an_unchecked_metric_are_refused() {
    let d = def();
    assert!(matches!(
        evaluate(&d, "aov", &[], &EvalEnv::default()),
        Err(EvalError::MetricReference(id)) if id == "revenue" || id == "order_count"
    ));
    // SUM over text: the checker refuses it, so it never runs
    let bad = with(agg(AggFunc::Sum, prop("Order", "status")));
    assert!(matches!(run(&bad, &[]), Err(EvalError::NotChecked(_))));
    assert!(matches!(
        evaluate(&d, "nope", &[], &EvalEnv::default()),
        Err(EvalError::NotChecked(_))
    ));
}

// ---- C3: aggregates ---------------------------------------------------------------------------

fn amounts(xs: &[&str]) -> Vec<MetricRow> {
    xs.iter()
        .map(|a| {
            if *a == "null" {
                row(&[("amount", Value::Null)])
            } else {
                row(&[("amount", t(a))])
            }
        })
        .collect()
}

#[test]
fn every_aggregate_skips_nulls_and_count_counts_non_null_values() {
    let rows = amounts(&["1.10", "null", "2.20", "2.20"]);
    let a = || prop("Order", "amount");
    for (f, want) in [
        (AggFunc::Sum, "5.50"),
        (AggFunc::Count, "3"),
        (AggFunc::CountDistinct, "2"),
        (AggFunc::Min, "1.10"),
        (AggFunc::Max, "2.20"),
        (AggFunc::Avg, "1.833333"),
    ] {
        assert_eq!(shown(run(&with(agg(f, a())), &rows)), want, "{f:?}");
    }
    // all null: count is 0, the rest null
    let rows = amounts(&["null", "null"]);
    assert_eq!(shown(run(&with(agg(AggFunc::Count, a())), &rows)), "0");
    assert_eq!(shown(run(&with(agg(AggFunc::Sum, a())), &rows)), "null");
}

#[test]
fn an_aggregate_filter_counts_only_rows_where_it_holds() {
    let filtered = MetricExpr::Agg {
        func: AggFunc::Sum,
        arg: Box::new(prop("Order", "amount")),
        filter: Some(Box::new(cmp(
            CmpOp::Eq,
            prop("Order", "status"),
            txt("paid"),
        ))),
    };
    let rows = vec![
        row(&[("amount", t("1.00")), ("status", t("paid"))]),
        row(&[("amount", t("2.00")), ("status", t("open"))]),
        row(&[("amount", t("4.00")), ("status", Value::Null)]),
    ];
    assert_eq!(shown(run(&with(filtered), &rows)), "1.00");
}

#[test]
fn metric_filters_drop_rows_and_an_empty_result_follows_on_empty() {
    let mut d = with(agg(AggFunc::Sum, prop("Order", "amount")));
    let m = d.metrics.last_mut().unwrap();
    m.filters
        .push(cmp(CmpOp::Ne, prop("Order", "status"), txt("void")));
    let rows = vec![
        row(&[("amount", t("1.00")), ("status", t("void"))]),
        row(&[("amount", t("2.00")), ("status", Value::Null)]),
    ];
    // both rows are dropped (one false, one null): on_empty Zero gives zero at the metric's scale
    assert_eq!(shown(run(&d, &rows)), "0.00");
    d.metrics.last_mut().unwrap().on_empty = Some(OnEmpty::Null);
    assert_eq!(shown(run(&d, &rows)), "null");
    assert_eq!(shown(run(&d, &[])), "null");
}

#[test]
fn count_distinct_is_exact_across_scales_and_past_its_budget_is_an_error() {
    let rows = amounts(&["1.5", "1.50", "-0.00", "0", "2"]);
    assert_eq!(
        shown(run(
            &with(agg(AggFunc::CountDistinct, prop("Order", "amount"))),
            &rows
        )),
        "3"
    );
    let many: Vec<MetricRow> = (0..10_000)
        .map(|i| row(&[("note", t(&format!("n{i}")))]))
        .collect();
    let d = with(agg(AggFunc::CountDistinct, prop("Order", "note")));
    assert_eq!(shown(run(&d, &many)), "10000");
    let tight = EvalEnv {
        distinct_budget_bytes: 4096,
        ..EvalEnv::default()
    };
    assert!(matches!(
        evaluate(&d, "m", &many, &tight),
        Err(EvalError::DistinctBudget)
    ));
    // PR #74 review: the budget holds while values stream in, not after every row was read and
    // copied — so it stops the scan before a later row is ever evaluated
    let mut then_bad = many;
    then_bad.push(row(&[("note", Value::List(vec![Value::Int(1)]))]));
    assert!(matches!(
        evaluate(&d, "m", &then_bad, &tight),
        Err(EvalError::DistinctBudget)
    ));
}

fn decimal_text() -> impl Strategy<Value = String> {
    (-99_999_999i64..99_999_999).prop_map(|c| {
        Decimal::parse(&c.to_string())
            .unwrap()
            .div(&Decimal::from_i64(100), 2)
            .unwrap()
            .to_string()
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 300, rng_seed: proptest::test_runner::RngSeed::Fixed(0xA66), ..ProptestConfig::default() })]

    /// PR 11 merges per-source partial sums: a decimal SUM must not depend on order or on parts.
    #[test]
    fn a_decimal_sum_is_the_same_in_any_order_and_any_split(xs in proptest::collection::vec(decimal_text(), 0..40), cut in 0usize..40, seed in any::<u64>()) {
        let sum = with(agg(AggFunc::Sum, prop("Order", "amount")));
        let whole = shown(run(&sum, &amounts(&xs.iter().map(String::as_str).collect::<Vec<_>>())));
        let mut ys = xs.clone();
        let mut s = seed;
        for i in (1..ys.len()).rev() {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ys.swap(i, (s >> 33) as usize % (i + 1));
        }
        prop_assert_eq!(&whole, &shown(run(&sum, &amounts(&ys.iter().map(String::as_str).collect::<Vec<_>>()))));
        let cut = cut.min(xs.len());
        let part = |p: &[String]| run(&sum, &amounts(&p.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
        let (a, b) = (part(&xs[..cut]), part(&xs[cut..]));
        let merged = match (a, b) {
            (MetricValue::Decimal(a), MetricValue::Decimal(b)) => a.add(&b).unwrap().to_string(),
            (MetricValue::Decimal(a), MetricValue::Null) | (MetricValue::Null, MetricValue::Decimal(a)) => a.to_string(),
            (MetricValue::Null, MetricValue::Null) => "0.00".into(),
            other => panic!("{other:?}"),
        };
        prop_assert_eq!(whole, merged);
    }

    #[test]
    fn count_distinct_is_the_size_of_the_set(xs in proptest::collection::vec(0u8..20, 0..60)) {
        let rows: Vec<MetricRow> = xs.iter().map(|x| row(&[("quantity", Value::Int(i64::from(*x)))])).collect();
        let want = xs.iter().collect::<std::collections::BTreeSet<_>>().len();
        prop_assert_eq!(shown(run(&with(agg(AggFunc::CountDistinct, prop("Order", "quantity"))), &rows)), want.to_string());
    }

    #[test]
    fn a_float_sum_has_the_same_bits_in_any_order(xs in proptest::collection::vec(-1e6f64..1e6, 0..30)) {
        let sum = with(agg(AggFunc::Sum, prop("Order", "weight")));
        let rows = |v: &[f64]| v.iter().map(|w| row(&[("weight", Value::Float(*w))])).collect::<Vec<_>>();
        let mut rev = xs.clone();
        rev.reverse();
        prop_assert_eq!(shown(run(&sum, &rows(&xs))), shown(run(&sum, &rows(&rev))));
    }
}

// ---- review: what the ontology rejects never runs; types tell the whole truth ----------------

#[test]
fn a_metric_the_ontology_rejects_never_runs() {
    // on_empty is required (ONT-METRIC-001): an undeclared empty result is ambiguous
    let mut d = with(agg(AggFunc::Count, prop("Order", "status")));
    d.metrics.last_mut().unwrap().on_empty = None;
    assert!(matches!(run(&d, &[]), Err(EvalError::NotChecked(_))));
    assert!(matches!(
        run(&d, &[row(&[("status", t("paid"))])]),
        Err(EvalError::NotChecked(_))
    ));
}

#[test]
fn on_empty_null_makes_even_a_count_nullable() {
    let mut d = with(agg(AggFunc::Count, prop("Order", "status")));
    d.metrics.last_mut().unwrap().on_empty = Some(OnEmpty::Null);
    assert!(d.metric_types()["m"].nullable);
    let out = evaluate(&d, "m", &[], &EvalEnv::default()).unwrap();
    assert_eq!((out.value, out.ty.nullable), (MetricValue::Null, true));
    // on_empty zero leaves a count non-nullable
    assert!(!with(agg(AggFunc::Count, prop("Order", "status"))).metric_types()["m"].nullable);
}

#[test]
fn a_stored_decimal_with_more_places_than_declared_is_refused_not_rounded() {
    let d = def();
    for bad in [t("1.005"), Value::Float(10.005)] {
        let r = evaluate(
            &d,
            "revenue",
            &[row(&[("amount", bad.clone())])],
            &EvalEnv::default(),
        );
        assert!(matches!(r, Err(EvalError::Decode { .. })), "{bad:?}: {r:?}");
    }
    // trailing zeros are the same value
    let v = evaluate(
        &d,
        "revenue",
        &[row(&[("amount", t("1.500"))])],
        &EvalEnv::default(),
    );
    assert_eq!(v.unwrap().value.to_string(), "1.50");
}

#[test]
fn a_metric_prepared_once_evaluates_many_groups() {
    use aikoql_kernel::knowledge::metric_eval::prepare;
    let d = def();
    let p = prepare(&d, "revenue").unwrap();
    let env = EvalEnv::default();
    let groups = [amounts(&["1.00", "2.00"]), amounts(&["0.10"]), vec![]];
    let got: Vec<String> = groups
        .iter()
        .map(|g| p.evaluate(g, &env).unwrap().value.to_string())
        .collect();
    let want: Vec<String> = groups
        .iter()
        .map(|g| evaluate(&d, "revenue", g, &env).unwrap().value.to_string())
        .collect();
    assert_eq!(got, want);
    assert_eq!(got, ["3.00", "0.10", "0.00"]);
    assert!(matches!(
        prepare(&d, "aov"),
        Err(EvalError::MetricReference(_))
    ));
    assert!(matches!(prepare(&d, "nope"), Err(EvalError::NotChecked(_))));
}

/// PR #74 review follow-up: a sum is one answer for the same rows in any order — an integer sum
/// past i64 on the way that ends inside it, and a 38-digit decimal sum the same.
#[test]
fn a_sum_does_not_depend_on_the_row_order() {
    let q = |i: i64| row(&[("quantity", Value::Int(i))]);
    let sum = with(agg(AggFunc::Sum, prop("Order", "quantity")));
    for rows in [
        [q(i64::MAX), q(1), q(-1)],
        [q(i64::MAX), q(-1), q(1)],
        [q(1), q(i64::MAX), q(-1)],
    ] {
        assert_eq!(shown(run(&sum, &rows)), i64::MAX.to_string());
    }
    let mut dec = with(agg(AggFunc::Sum, prop("Order", "amount")));
    dec.property_defs.get_mut("amount").unwrap().decimal = Some((38, 0));
    let nines = "9".repeat(38);
    let a = |s: &str| row(&[("amount", t(s))]);
    for rows in [
        [a(&nines), a("1"), a("-1")],
        [a(&nines), a("-1"), a("1")],
        [a("1"), a(&nines), a("-1")],
    ] {
        assert_eq!(shown(run(&dec, &rows)), nines);
    }
    // a total that does not fit is refused in every order
    for rows in [[a(&nines), a("1")], [a("1"), a(&nines)]] {
        assert!(
            shown(run(&dec, &rows)).starts_with("error"),
            "{}",
            shown(run(&dec, &rows))
        );
    }
}

/// C10 (Dataset B): a row whose argument is null passed the filters (it is counted) but gave no
/// value (it is not a row of the sum), wherever it falls among the rows.
#[test]
fn a_null_argument_is_counted_but_gives_no_value_wherever_it_is_read() {
    let d = def();
    let null = || row(&[("amount", Value::Null), ("status", t("paid"))]);
    let paid = |a: &str| row(&[("amount", t(a)), ("status", t("paid"))]);
    for rows in [
        vec![null(), paid("10.00"), null()],
        vec![paid("10.00"), null(), null()],
        vec![null(), null(), paid("10.00")],
    ] {
        let sum = evaluate(&d, "revenue", &rows, &EvalEnv::default()).unwrap();
        assert_eq!((sum.counted, sum.contributed), (3, 1));
        assert_eq!(sum.value.to_string(), "10.00");
        let count = evaluate(&d, "order_count", &rows, &EvalEnv::default()).unwrap();
        assert_eq!((count.counted, count.contributed), (3, 3));
    }
    // every value null: counted, no value, the sum's empty value
    let rows = [null(), null()];
    let sum = evaluate(&d, "revenue", &rows, &EvalEnv::default()).unwrap();
    assert_eq!((sum.counted, sum.contributed), (2, 0));
}
