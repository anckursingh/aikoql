//! PR 10 C5: `convert_currency(amount, code, table)` through a declared rate table. Exactly one
//! rate row per currency pair; a currency to itself is the identity; no inverse rate and no
//! path through a third currency is ever guessed; a missing, repeated or non-positive rate is
//! an error that names the table and the pair, never the rate.

mod ontology_shop;

use aikoql_kernel::knowledge::decimal::Decimal;
use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError, MetricRow};
use aikoql_kernel::{Aggregation, MetricExpr, OntologyDef, PropertyMap, Value};
use ontology_shop::{agg, class, lit, metric, prop, shop};
use proptest::prelude::*;
use std::collections::BTreeMap;

fn convert(amount: MetricExpr, code: &str, table: &str) -> MetricExpr {
    MetricExpr::Call {
        function: "convert_currency".into(),
        args: vec![
            amount,
            lit(Literal::Text(code.into())),
            lit(Literal::Text(table.into())),
        ],
    }
}

fn def(expression: MetricExpr) -> OntologyDef {
    let mut d = shop();
    class(
        &mut d,
        "FxRate",
        &[
            ("from_currency", "Text"),
            ("to_currency", "Text"),
            ("rate", "Float"),
        ],
    );
    d.metrics
        .push(metric("m", expression, Aggregation::NonAdditive));
    d
}

/// SUM(convert_currency(Order.amount, code, FxRate)).
fn per_row(code: &str) -> OntologyDef {
    def(agg(
        AggFunc::Sum,
        convert(prop("Order", "amount"), code, "FxRate"),
    ))
}

fn rate(from: &str, to: &str, r: Value) -> PropertyMap {
    let mut p = PropertyMap::new();
    p.insert("from_currency".into(), Value::Text(from.into()));
    p.insert("to_currency".into(), Value::Text(to.into()));
    p.insert("rate".into(), r);
    p
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn orders(amounts: &[&str]) -> Vec<MetricRow> {
    amounts
        .iter()
        .map(|a| {
            let mut o = PropertyMap::new();
            o.insert("amount".into(), t(a));
            MetricRow::from([("Order".to_string(), o)])
        })
        .collect()
}

fn run(d: &OntologyDef, amounts: &[&str], rates: Vec<PropertyMap>) -> Result<String, EvalError> {
    let tables = BTreeMap::from([("FxRate".to_string(), rates)]);
    let env = EvalEnv {
        rate_tables: Some(&tables),
        ..EvalEnv::default()
    };
    evaluate(d, "m", &orders(amounts), &env).map(|e| e.value.to_string())
}

fn problem(r: Result<String, EvalError>) -> &'static str {
    match r {
        Err(EvalError::Rates {
            table,
            from,
            to,
            problem,
        }) => {
            assert_eq!(
                (table.as_str(), from.as_str(), to.as_str()),
                ("FxRate", "EUR", "USD")
            );
            problem
        }
        other => panic!("not a rate error: {other:?}"),
    }
}

#[test]
fn an_amount_converts_exactly_at_the_one_declared_rate() {
    let usd = per_row("USD");
    for r in [t("1.0850"), Value::Float(1.085)] {
        assert_eq!(
            run(&usd, &["10.00", "0.10"], vec![rate("EUR", "USD", r)]).unwrap(),
            "10.958500"
        );
    }
    // after the aggregate too: convert_currency(SUM(amount))
    let after = def(convert(
        agg(AggFunc::Sum, prop("Order", "amount")),
        "USD",
        "FxRate",
    ));
    assert_eq!(
        run(
            &after,
            &["10.00", "0.10"],
            vec![rate("EUR", "USD", t("1.0850"))]
        )
        .unwrap(),
        "10.958500"
    );
}

#[test]
fn a_currency_to_itself_needs_no_rate() {
    assert_eq!(
        run(&per_row("EUR"), &["10.00"], vec![]).unwrap(),
        "10.000000"
    );
}

#[test]
fn no_inverse_and_no_third_currency_is_ever_guessed() {
    let usd = per_row("USD");
    assert_eq!(
        problem(run(&usd, &["1.00"], vec![rate("USD", "EUR", t("0.92"))])),
        "no rate for this pair"
    );
    assert_eq!(
        problem(run(
            &usd,
            &["1.00"],
            vec![rate("EUR", "GBP", t("0.85")), rate("GBP", "USD", t("1.27"))]
        )),
        "no rate for this pair"
    );
}

#[test]
fn a_repeated_or_unusable_rate_is_an_error_that_never_shows_the_rate() {
    let usd = per_row("USD");
    let same = || rate("EUR", "USD", t("1.0850"));
    assert_eq!(
        problem(run(&usd, &["1.00"], vec![same(), same()])),
        "more than one rate for this pair"
    );
    for bad in [
        t("0"),
        t("-1.5"),
        t("abc-secret"),
        Value::Null,
        Value::Bool(true),
        Value::Float(f64::NAN),
    ] {
        let r = run(&usd, &["1.00"], vec![rate("EUR", "USD", bad.clone())]);
        let shown = r.as_ref().unwrap_err().to_string();
        assert!(
            !shown.contains("secret") && !shown.contains("1.5"),
            "{shown}"
        );
        assert_eq!(
            problem(r),
            "a rate that is not a positive number",
            "{bad:?}"
        );
    }
}

#[test]
fn without_a_rate_table_a_conversion_is_an_error_but_a_null_amount_is_null() {
    let usd = per_row("USD");
    let env = EvalEnv::default();
    assert!(matches!(
        evaluate(&usd, "m", &orders(&["1.00"]), &env),
        Err(EvalError::Rates {
            problem: "no rate table",
            ..
        })
    ));
    let mut o = PropertyMap::new();
    o.insert("amount".into(), Value::Null);
    let row = MetricRow::from([("Order".to_string(), o)]);
    assert_eq!(
        evaluate(&usd, "m", &[row], &env).unwrap().value.to_string(),
        "null"
    );
}

#[test]
fn a_product_past_38_digits_is_an_overflow() {
    let r = run(
        &per_row("USD"),
        &["9999999999.99"],
        vec![rate("EUR", "USD", t("100000000000000000000000000000"))],
    );
    assert_eq!(r, Err(EvalError::Overflow));
}

#[test]
fn a_malformed_code_or_table_never_runs() {
    for d in [
        per_row("usd"),
        per_row("US"),
        def(agg(
            AggFunc::Sum,
            convert(prop("Order", "amount"), "USD", "Nope"),
        )),
        def(agg(
            AggFunc::Sum,
            convert(prop("Order", "quantity"), "USD", "FxRate"),
        )),
    ] {
        assert!(matches!(
            run(&d, &["1.00"], vec![]),
            Err(EvalError::NotChecked(_))
        ));
    }
}

fn cents() -> impl Strategy<Value = String> {
    (-99_999_999i64..99_999_999).prop_map(|c| {
        Decimal::from_i64(c)
            .div(&Decimal::from_i64(100), 2)
            .unwrap()
            .to_string()
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, rng_seed: proptest::test_runner::RngSeed::Fixed(0xFC5), ..ProptestConfig::default() })]

    /// With a rate of at most 4 decimals, each converted amount is exact at scale 6, so
    /// converting each row and converting the sum agree to the last digit.
    #[test]
    fn converting_rows_or_their_sum_agrees(xs in prop::collection::vec(cents(), 1..40), r in 1i64..100_000_000) {
        let r = Decimal::from_i64(r).div(&Decimal::from_i64(10_000), 4).unwrap().to_string();
        let rates = || vec![rate("EUR", "USD", t(&r))];
        let amounts: Vec<&str> = xs.iter().map(String::as_str).collect();
        let after = def(convert(agg(AggFunc::Sum, prop("Order", "amount")), "USD", "FxRate"));
        let rows = run(&per_row("USD"), &amounts, rates());
        prop_assert!(rows.is_ok(), "{:?}", rows);
        prop_assert_eq!(rows, run(&after, &amounts, rates()));
    }
}

/// PR #74 review: the product is taken at the scale the checker declares (`max(amount scale, 6)`),
/// never at amount scale + rate scale — a DECIMAL(38,38) amount times a one-digit rate fits.
#[test]
fn a_high_scale_amount_converts_at_its_declared_scale() {
    let mut usd = per_row("USD");
    usd.property_defs.get_mut("amount").unwrap().decimal = Some((38, 38));
    let tiny = |d: u32| format!("0.{}{d}", "0".repeat(37));
    let r15 = || vec![rate("EUR", "USD", t("1.5"))];
    // exact: 2e-38 * 1.5 = 3e-38
    assert_eq!(run(&usd, &[&tiny(2)], r15()).unwrap(), tiny(3));
    // rounded half away from zero: 1e-38 * 1.5 = 1.5e-38 -> 2e-38
    assert_eq!(run(&usd, &[&tiny(1)], r15()).unwrap(), tiny(2));
    // a product past 38 digits is still an overflow
    let mut big = per_row("USD");
    big.property_defs.get_mut("amount").unwrap().decimal = Some((38, 2));
    let max = format!("{}.99", "9".repeat(36));
    assert!(matches!(
        run(&big, &[&max], vec![rate("EUR", "USD", t("10"))]),
        Err(EvalError::Overflow)
    ));
}
