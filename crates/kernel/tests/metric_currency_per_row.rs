//! PR 11 C1a (R11): an amount's currency can come from a sibling Text property of each row
//! (`currency_property`), so one table holds EUR, INR and USD amounts. The checker types such an
//! amount as a per-row currency: it may be added to an amount of the same source, multiplied by a
//! plain number, counted, or converted, but never summed, averaged, ranged or compared before a
//! conversion. The evaluator reads the code per row; a missing or malformed code is a typed error
//! that names the property and never the value.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, CmpOp, Literal, SemType};
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError, MetricRow};
use aikoql_kernel::{Aggregation, MetricExpr, OntologyDef, PropertyMap, Value};
use ontology_shop::{agg, class, found, lit, metric, prop, shop};
use proptest::prelude::*;
use std::collections::BTreeMap;

fn text(s: &str) -> MetricExpr {
    lit(Literal::Text(s.into()))
}

fn convert(amount: MetricExpr, to: &str) -> MetricExpr {
    MetricExpr::Call {
        function: "convert_currency".into(),
        args: vec![amount, text(to), text("FxRate")],
    }
}

fn bin(op: ArithOp, l: MetricExpr, r: MetricExpr) -> MetricExpr {
    MetricExpr::Arith {
        op,
        left: Box::new(l),
        right: Box::new(r),
    }
}

/// The shop plus a `Sale` class whose `price` and `discount` take their currency from `code`.
fn sales() -> OntologyDef {
    let mut d = shop();
    class(
        &mut d,
        "Sale",
        &[("price", "Float"), ("discount", "Float"), ("code", "Text")],
    );
    for p in ["price", "discount"] {
        let pd = d.property_defs.get_mut(p).unwrap();
        pd.decimal = Some((18, 2));
        pd.currency_property = Some("code".into());
    }
    class(
        &mut d,
        "FxRate",
        &[
            ("from_currency", "Text"),
            ("to_currency", "Text"),
            ("rate", "Float"),
        ],
    );
    d
}

fn with(expression: MetricExpr) -> OntologyDef {
    let mut d = sales();
    d.metrics
        .push(metric("m", expression, Aggregation::NonAdditive));
    d
}

fn codes(d: &OntologyDef) -> Vec<String> {
    found(d).into_iter().map(|(c, _, _)| c).collect()
}

fn ty(expression: MetricExpr) -> SemType {
    let d = with(expression);
    assert!(codes(&d).is_empty(), "{:?}", codes(&d));
    d.metric_types().remove("m").expect("typed")
}

fn sale(price: Option<&str>, code: Option<&str>) -> MetricRow {
    let mut p = PropertyMap::new();
    p.insert(
        "price".into(),
        price.map_or(Value::Null, |v| Value::Text(v.into())),
    );
    p.insert(
        "code".into(),
        code.map_or(Value::Null, |v| Value::Text(v.into())),
    );
    MetricRow::from([("Sale".to_string(), p)])
}

fn rate(from: &str, to: &str, r: &str) -> PropertyMap {
    let mut p = PropertyMap::new();
    p.insert("from_currency".into(), Value::Text(from.into()));
    p.insert("to_currency".into(), Value::Text(to.into()));
    p.insert("rate".into(), Value::Text(r.into()));
    p
}

fn rates() -> Vec<PropertyMap> {
    vec![
        rate("EUR", "USD", "1.084500"),
        rate("INR", "USD", "0.012010"),
    ]
}

fn run(rows: &[MetricRow], rates: Vec<PropertyMap>) -> Result<String, EvalError> {
    let d = with(agg(AggFunc::Sum, convert(prop("Sale", "price"), "USD")));
    let tables = BTreeMap::from([("FxRate".to_string(), rates)]);
    let env = EvalEnv {
        rate_tables: Some(&tables),
        ..EvalEnv::default()
    };
    evaluate(&d, "m", rows, &env).map(|e| e.value.to_string())
}

// ---- codec ---------------------------------------------------------------------------------

#[test]
fn currency_property_round_trips_through_the_codec() {
    let d = sales();
    let back = OntologyDef::decode(&d.to_property_map()).unwrap();
    assert_eq!(
        back.property_defs["price"].currency_property.as_deref(),
        Some("code")
    );
    assert_eq!(back.property_defs["price"], d.property_defs["price"]);
}

#[test]
fn a_property_with_both_a_fixed_and_a_per_row_currency_does_not_decode() {
    let mut d = sales();
    d.property_defs.get_mut("price").unwrap().currency = Some("EUR".into());
    let e = OntologyDef::decode(&d.to_property_map()).unwrap_err();
    assert!(e.to_string().contains("currency"), "{e}");
}

#[test]
fn currency_property_must_name_a_text_property_its_class_lists() {
    // absent; not Text; Text but listed by another class (Customer)
    for target in ["missing", "discount", "region"] {
        let mut d = sales();
        d.property_defs.get_mut("price").unwrap().currency_property = Some(target.into());
        assert!(
            codes(&d).contains(&"ONT-STRUCT-010".to_string()),
            "{target}: {:?}",
            codes(&d)
        );
    }
    assert!(codes(&sales()).is_empty(), "{:?}", codes(&sales()));
}

#[test]
fn currency_property_is_for_a_numeric_amount() {
    let mut d = sales();
    let code = d.property_defs.get_mut("code").unwrap();
    code.currency_property = Some("code".into());
    assert!(
        codes(&d).contains(&"ONT-STRUCT-010".to_string()),
        "{:?}",
        codes(&d)
    );
}

// ---- checker -------------------------------------------------------------------------------

#[test]
fn a_converted_per_row_amount_has_the_target_currency() {
    let t = ty(agg(AggFunc::Sum, convert(prop("Sale", "price"), "USD")));
    assert_eq!(t.currency.as_deref(), Some("USD"));
}

#[test]
fn amounts_of_one_per_row_source_combine_and_scale_before_conversion() {
    let net = bin(
        ArithOp::Sub,
        prop("Sale", "price"),
        prop("Sale", "discount"),
    );
    let doubled = bin(ArithOp::Mul, net.clone(), lit(Literal::Int(2)));
    let t = ty(agg(AggFunc::Sum, convert(doubled, "USD")));
    assert_eq!(t.currency.as_deref(), Some("USD"));
}

#[test]
fn a_per_row_amount_is_never_aggregated_or_compared_before_conversion() {
    for func in [AggFunc::Sum, AggFunc::Avg, AggFunc::Min, AggFunc::Max] {
        let d = with(agg(func, prop("Sale", "price")));
        assert!(
            codes(&d).contains(&"ONT-TYPE-011".to_string()),
            "{func:?}: {:?}",
            codes(&d)
        );
    }
    let tagged = MetricExpr::Literal {
        value: Literal::Decimal("10.00".into()),
        unit: None,
        currency: Some("EUR".into()),
    };
    let cmp = MetricExpr::Compare {
        op: CmpOp::Gt,
        left: Box::new(prop("Sale", "price")),
        right: Box::new(tagged),
    };
    let d = with(agg(
        AggFunc::Count,
        MetricExpr::If {
            cond: Box::new(cmp),
            then: Box::new(prop("Sale", "code")),
            otherwise: Box::new(lit(Literal::Null)),
        },
    ));
    assert!(
        codes(&d).contains(&"ONT-TYPE-011".to_string()),
        "{:?}",
        codes(&d)
    );
    // a per-row amount never meets a fixed-currency amount either
    let mixed = bin(ArithOp::Add, prop("Sale", "price"), prop("Order", "amount"));
    let d = with(agg(AggFunc::Sum, convert(mixed, "USD")));
    assert!(!codes(&d).is_empty(), "per-row + EUR amount was accepted");
}

#[test]
fn per_row_amounts_may_be_counted() {
    let t = ty(agg(AggFunc::Count, prop("Sale", "price")));
    assert_eq!(t.currency, None);
    let t = ty(agg(AggFunc::CountDistinct, prop("Sale", "price")));
    assert_eq!(t.currency, None);
}

// ---- evaluator -----------------------------------------------------------------------------

#[test]
fn each_row_converts_at_its_own_currency() {
    let rows = [
        sale(Some("120.50"), Some("EUR")),
        sale(Some("25000.00"), Some("INR")),
        sale(Some("49.99"), Some("USD")),
        sale(None, Some("EUR")), // a null amount is skipped
        sale(None, None),        // and needs no code
    ];
    // 130.682250 + 300.250000 + 49.99 (USD needs no rate)
    assert_eq!(run(&rows, rates()).unwrap(), "480.922250");
}

#[test]
fn a_tie_rounds_half_away_from_zero_per_row() {
    let rows = [
        sale(Some("1000.05"), Some("INR")),
        sale(Some("-1000.05"), Some("INR")),
        sale(Some("1000.05"), Some("INR")),
    ];
    // ±12.0106005 → ±12.010601; half-even would give 12.010600
    assert_eq!(run(&rows, rates()).unwrap(), "12.010601");
}

#[test]
fn a_missing_or_malformed_code_is_an_error_naming_the_property_never_the_value() {
    let canary = "<script>eu";
    for code in [
        None,
        Some(""),
        Some("eur"),
        Some("EURO"),
        Some(canary),
        Some("E1R"),
    ] {
        let r = run(
            &[sale(Some("1.00"), Some("EUR")), sale(Some("2.00"), code)],
            rates(),
        );
        let e = r.expect_err(&format!("{code:?} was accepted"));
        let msg = e.to_string();
        assert!(msg.contains("Sale.code") || msg.contains("code"), "{msg}");
        assert!(!msg.contains(canary), "the value leaked: {msg}");
        if let Some(c) = code.filter(|c| !c.is_empty()) {
            assert!(!msg.contains(c), "the value leaked: {msg}");
        }
    }
}

#[test]
fn a_valid_code_without_a_rate_names_the_pair() {
    let e = run(&[sale(Some("1.00"), Some("GBP"))], rates()).unwrap_err();
    match e {
        EvalError::Rates { from, to, .. } => {
            assert_eq!((from.as_str(), to.as_str()), ("GBP", "USD"))
        }
        other => panic!("not a rate error: {other:?}"),
    }
}

#[test]
fn a_fixed_currency_is_unchanged() {
    // the static path still converts through the property's declared currency
    let mut d = sales();
    d.metrics.push(metric(
        "eur",
        agg(AggFunc::Sum, convert(prop("Order", "amount"), "USD")),
        Aggregation::Additive,
    ));
    assert!(codes(&d).is_empty(), "{:?}", codes(&d));
    let mut o = PropertyMap::new();
    o.insert("amount".into(), Value::Text("10.00".into()));
    let tables = BTreeMap::from([("FxRate".to_string(), rates())]);
    let env = EvalEnv {
        rate_tables: Some(&tables),
        ..EvalEnv::default()
    };
    let rows = [MetricRow::from([("Order".to_string(), o)])];
    assert_eq!(
        evaluate(&d, "eur", &rows, &env).unwrap().value.to_string(),
        "10.845000"
    );
}

// ---- seeded fuzz against a brute-force reference ---------------------------------------------

fn reference(rows: &[(i64, &str)]) -> String {
    // integer cents × integer micro-rate, rounded half away from zero to 6 places, then summed
    let micro = |c: &str| match c {
        "EUR" => 1_084_500i128,
        "INR" => 12_010,
        _ => 1_000_000,
    };
    let mut total: i128 = 0; // in 1e-6
    for (cents, code) in rows {
        if *code == "USD" {
            total += i128::from(*cents) * 10_000;
            continue;
        }
        let p = i128::from(*cents) * micro(code); // 1e-8
        let q = (p.abs() + 50) / 100 * p.signum(); // half away from zero → 1e-6
        total += q;
    }
    let sign = if total < 0 { "-" } else { "" };
    let a = total.abs();
    format!("{sign}{}.{:06}", a / 1_000_000, a % 1_000_000)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, rng_seed: proptest::test_runner::RngSeed::Fixed(20261212), ..ProptestConfig::default() })]
    #[test]
    fn mixed_currency_sums_match_the_reference(
        rows in proptest::collection::vec((-10_000_000i64..10_000_000, 0usize..3), 1..40)
    ) {
        let codes = ["EUR", "INR", "USD"];
        let picked: Vec<(i64, &str)> = rows.iter().map(|(c, i)| (*c, codes[*i])).collect();
        let metric_rows: Vec<MetricRow> = picked
            .iter()
            .map(|(c, code)| {
                let s = format!("{}{}.{:02}", if *c < 0 { "-" } else { "" }, c.abs() / 100, c.abs() % 100);
                sale(Some(&s), Some(code))
            })
            .collect();
        let got = run(&metric_rows, rates()).unwrap();
        let want = reference(&picked);
        // same number: an all-USD sum keeps scale 2, so trailing zeros may differ
        prop_assert_eq!(got.trim_end_matches('0').trim_end_matches('.'), want.trim_end_matches('0').trim_end_matches('.'));
    }
}
