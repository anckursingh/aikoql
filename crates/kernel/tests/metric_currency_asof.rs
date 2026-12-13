//! PR 11 C1b (R6, owner 2026-12-12): a dated rate table. A rate row carries `effective_from`
//! and an optional `effective_to` (a half-open interval of dates, read in the metric's time zone)
//! and may carry a `rate_type`. The rate used for a row is the one in effect on that row's local
//! date, of the rate type the conversion names. A gap, an overlap, two rows for one date, or a
//! table mixing dated and undated rows is a typed error, never a silent pick. An undated table
//! keeps the one-row-per-pair rule and needs no time semantics.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError, MetricRow};
use aikoql_kernel::{
    Aggregation, MetricExpr, OntologyDef, PropertyMap, SemanticRef, TimeSemantics, Value,
};
use ontology_shop::{agg, class, found, lit, metric, prop, shop};
use proptest::prelude::*;
use std::collections::BTreeMap;

const NY: &str = "-05:00"; // a fixed offset keeps the zone database out of these tests

fn text(s: &str) -> MetricExpr {
    lit(Literal::Text(s.into()))
}

fn convert(rate_type: Option<&str>) -> MetricExpr {
    let mut args = vec![prop("Sale", "price"), text("USD"), text("FxRate")];
    args.extend(rate_type.map(text));
    MetricExpr::Call {
        function: "convert_currency".into(),
        args,
    }
}

/// Sales in a per-row currency, timed by `at`, and a dated FxRate table (with or without
/// `rate_type`).
fn def(rate_type_column: bool, timed: bool, conversion: MetricExpr) -> OntologyDef {
    let mut d = shop();
    class(
        &mut d,
        "Sale",
        &[("price", "Float"), ("code", "Text"), ("at", "DateTime")],
    );
    let price = d.property_defs.get_mut("price").unwrap();
    price.decimal = Some((18, 2));
    price.currency_property = Some("code".into());
    let mut fx = vec![
        ("from_currency", "Text"),
        ("to_currency", "Text"),
        ("rate", "Float"),
        ("effective_from", "Date"),
        ("effective_to", "Date"),
    ];
    if rate_type_column {
        fx.push(("rate_type", "Text"));
    }
    class(&mut d, "FxRate", &fx);
    let mut m = metric("m", agg(AggFunc::Sum, conversion), Aggregation::Additive);
    if timed {
        m.time = Some(TimeSemantics {
            time: SemanticRef::Property {
                class: "Sale".into(),
                property: "at".into(),
            },
            timezone: NY.into(),
        });
    }
    d.metrics.push(m);
    d
}

fn codes(d: &OntologyDef) -> Vec<String> {
    found(d).into_iter().map(|(c, _, _)| c).collect()
}

fn sale(price: &str, code: &str, at: &str) -> MetricRow {
    let mut p = PropertyMap::new();
    p.insert("price".into(), Value::Text(price.into()));
    p.insert("code".into(), Value::Text(code.into()));
    p.insert("at".into(), Value::Text(at.into()));
    MetricRow::from([("Sale".to_string(), p)])
}

fn rate(
    from: &str,
    r: &str,
    kind: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> PropertyMap {
    let mut p = PropertyMap::new();
    p.insert("from_currency".into(), Value::Text(from.into()));
    p.insert("to_currency".into(), Value::Text("USD".into()));
    p.insert("rate".into(), Value::Text(r.into()));
    let date = |d: Option<&str>| d.map_or(Value::Null, |d| Value::Text(d.into()));
    p.insert("effective_from".into(), date(since));
    p.insert("effective_to".into(), date(until));
    if let Some(k) = kind {
        p.insert("rate_type".into(), Value::Text(k.into()));
    }
    p
}

/// Dataset B's EUR and INR closing rates, plus an average row that must never be used.
fn table() -> Vec<PropertyMap> {
    vec![
        rate(
            "EUR",
            "1.084500",
            Some("closing"),
            Some("2026-01-01"),
            Some("2026-02-01"),
        ),
        rate(
            "EUR",
            "1.079250",
            Some("closing"),
            Some("2026-02-01"),
            Some("2026-03-01"),
        ),
        rate("EUR", "1.090000", Some("closing"), Some("2026-03-01"), None),
        rate(
            "INR",
            "0.012010",
            Some("closing"),
            Some("2026-01-01"),
            Some("2026-02-01"),
        ),
        rate("INR", "0.011980", Some("closing"), Some("2026-02-01"), None),
        rate("EUR", "1.080000", Some("average"), Some("2026-01-01"), None),
    ]
}

fn run(d: &OntologyDef, rows: &[MetricRow], rates: Vec<PropertyMap>) -> Result<String, EvalError> {
    assert!(codes(d).is_empty(), "{:?}", codes(d));
    let tables = BTreeMap::from([("FxRate".to_string(), rates)]);
    let env = EvalEnv {
        rate_tables: Some(&tables),
        ..EvalEnv::default()
    };
    evaluate(d, "m", rows, &env).map(|e| e.value.to_string())
}

fn closing() -> OntologyDef {
    def(true, true, convert(Some("closing")))
}

// ---- checker -------------------------------------------------------------------------------

#[test]
fn a_date_property_is_a_date() {
    let d = closing();
    let t = d.metric_types().remove("m").expect("typed");
    assert_eq!(t.currency.as_deref(), Some("USD"));
    assert!(codes(&d).is_empty(), "{:?}", codes(&d));
}

#[test]
fn a_dated_table_needs_the_metric_s_time() {
    let d = def(true, false, convert(Some("closing")));
    assert!(
        codes(&d).contains(&"ONT-TYPE-007".to_string()),
        "{:?}",
        codes(&d)
    );
}

#[test]
fn a_dated_table_with_a_time_that_is_not_a_timestamp_property_is_refused() {
    // the evaluator reads a row's time only from a timestamp property: anything else is refused
    // by the checker (ONT-TYPE-008), so no metric reaches the evaluator to fail on every row
    for time in [
        SemanticRef::Class("Sale".into()),
        SemanticRef::Property {
            class: "Sale".into(),
            property: "code".into(),
        },
    ] {
        let mut d = closing();
        d.metrics.last_mut().unwrap().time.as_mut().unwrap().time = time.clone();
        assert!(
            codes(&d).contains(&"ONT-TYPE-008".to_string()),
            "{time:?}: {:?}",
            codes(&d)
        );
        let tables = BTreeMap::from([("FxRate".to_string(), table())]);
        let env = EvalEnv {
            rate_tables: Some(&tables),
            ..EvalEnv::default()
        };
        let rows = [sale("1.00", "EUR", "2026-01-10T12:00:00-05:00")];
        assert!(matches!(
            evaluate(&d, "m", &rows, &env),
            Err(EvalError::NotChecked(_))
        ));
    }
}

#[test]
fn a_table_with_rate_types_needs_the_conversion_to_name_one() {
    let d = def(true, true, convert(None));
    assert!(
        codes(&d).contains(&"ONT-TYPE-007".to_string()),
        "{:?}",
        codes(&d)
    );
    // and a rate type on a table without the column is refused too
    let d = def(false, true, convert(Some("closing")));
    assert!(
        codes(&d).contains(&"ONT-TYPE-007".to_string()),
        "{:?}",
        codes(&d)
    );
    // the rate type is a literal text
    let d = def(
        true,
        true,
        MetricExpr::Call {
            function: "convert_currency".into(),
            args: vec![
                prop("Sale", "price"),
                text("USD"),
                text("FxRate"),
                prop("Sale", "code"),
            ],
        },
    );
    assert!(
        codes(&d).contains(&"ONT-TYPE-007".to_string()),
        "{:?}",
        codes(&d)
    );
}

// ---- evaluator -----------------------------------------------------------------------------

#[test]
fn the_rate_in_effect_on_the_row_s_local_date_is_used() {
    // 23:30 New York on Jan 31 is Feb 1 in UTC: January's rate
    let rows = [sale("200.00", "EUR", "2026-01-31T23:30:00-05:00")];
    assert_eq!(run(&closing(), &rows, table()).unwrap(), "216.900000");
    // 00:10 IST on Feb 1 is still Jan 31 in New York: January's INR rate
    let rows = [sale("9999.99", "INR", "2026-02-01T00:10:00+05:30")];
    assert_eq!(run(&closing(), &rows, table()).unwrap(), "120.099880");
    // the boundary day belongs to the later interval (half-open)
    let rows = [sale("100.00", "EUR", "2026-02-01T12:00:00-05:00")];
    assert_eq!(run(&closing(), &rows, table()).unwrap(), "107.925000");
    // an open end runs on
    let rows = [sale("100.00", "EUR", "2030-06-01T12:00:00-05:00")];
    assert_eq!(run(&closing(), &rows, table()).unwrap(), "109.000000");
}

#[test]
fn the_named_rate_type_is_the_only_one_used() {
    let d = def(true, true, convert(Some("average")));
    let rows = [sale("100.00", "EUR", "2026-02-15T12:00:00-05:00")];
    assert_eq!(run(&d, &rows, table()).unwrap(), "108.000000");
}

#[test]
fn rows_of_many_dates_each_take_their_own_rate() {
    let rows = [
        sale("120.50", "EUR", "2026-01-05T10:00:00+01:00"),
        sale("1500.00", "EUR", "2026-02-10T09:15:00+01:00"),
        sale("150000.00", "INR", "2026-03-03T11:00:00+05:30"),
        sale("49.99", "USD", "2026-01-20T08:00:00-05:00"),
    ];
    // 130.682250 + 1618.875000 + 1797.000000 + 49.99
    assert_eq!(run(&closing(), &rows, table()).unwrap(), "3596.547250");
}

fn rate_problem(r: Result<String, EvalError>) -> (String, &'static str) {
    match r {
        Err(EvalError::RateOn { date, problem, .. }) => (date, problem),
        other => panic!("not a dated rate error: {other:?}"),
    }
}

#[test]
fn a_date_no_rate_covers_is_an_error_naming_the_date() {
    let rows = [sale("10.00", "EUR", "2025-12-31T12:00:00-05:00")];
    let (date, problem) = rate_problem(run(&closing(), &rows, table()));
    assert_eq!(date, "2025-12-31");
    assert!(problem.contains("no rate"), "{problem}");
}

#[test]
fn overlapping_or_duplicate_rows_are_an_error_never_a_pick() {
    let mut t = table();
    t.push(rate(
        "EUR",
        "9.000000",
        Some("closing"),
        Some("2026-01-15"),
        Some("2026-01-20"),
    ));
    let rows = [sale("10.00", "EUR", "2026-01-16T12:00:00-05:00")];
    let (_, problem) = rate_problem(run(&closing(), &rows, t));
    assert!(problem.contains("more than one"), "{problem}");
}

#[test]
fn a_table_mixing_dated_and_undated_rows_is_an_error() {
    let mut t = table();
    t.push(rate("EUR", "1.000000", Some("closing"), None, None));
    let rows = [sale("10.00", "EUR", "2026-01-16T12:00:00-05:00")];
    assert!(run(&closing(), &rows, t).is_err());
}

#[test]
fn a_row_without_a_time_cannot_choose_a_rate() {
    let mut row = sale("10.00", "EUR", "x");
    row.get_mut("Sale")
        .unwrap()
        .insert("at".into(), Value::Null);
    assert!(run(&closing(), &[row], table()).is_err());
}

#[test]
fn the_rate_cache_is_keyed_by_date_too() {
    // the same pair on two dates must not reuse the first date's rate
    let rows = [
        sale("100.00", "EUR", "2026-01-10T12:00:00-05:00"),
        sale("100.00", "EUR", "2026-02-10T12:00:00-05:00"),
    ];
    // 108.450000 + 107.925000
    assert_eq!(run(&closing(), &rows, table()).unwrap(), "216.375000");
}

/// A rate that changes at noon: an RFC 3339 bound is an instant, not a day.
fn noon_change() -> Vec<PropertyMap> {
    let noon = "2026-01-15T12:00:00-05:00";
    vec![
        rate(
            "EUR",
            "1.000000",
            Some("closing"),
            Some("2026-01-01"),
            Some(noon),
        ),
        rate("EUR", "2.000000", Some("closing"), Some(noon), None),
    ]
}

#[test]
fn an_instant_bound_splits_a_day_and_the_cache_keeps_the_split() {
    // two rows of one local day, either side of noon: 100 × 1 + 100 × 2
    let rows = [
        sale("100.00", "EUR", "2026-01-15T10:00:00-05:00"),
        sale("100.00", "EUR", "2026-01-15T14:00:00-05:00"),
    ];
    assert_eq!(run(&closing(), &rows, noon_change()).unwrap(), "300.000000");
}

#[test]
fn a_date_with_no_time_against_an_instant_bound_is_an_error_never_a_guess() {
    // Jan 20 is after the noon end, yet a date alone cannot be placed against an instant
    let rows = [sale("100.00", "EUR", "2026-01-20")];
    let (date, problem) = rate_problem(run(&closing(), &rows, noon_change()));
    assert_eq!(date, "2026-01-20");
    assert!(problem.contains("instant"), "{problem}");
}

// ---- seeded fuzz: random interval tables against a brute-force reference ---------------------

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, rng_seed: proptest::test_runner::RngSeed::Fixed(20261212), ..ProptestConfig::default() })]
    #[test]
    fn interval_choice_matches_the_reference(
        cuts in proptest::collection::btree_set(1i64..60, 1..6),
        day in 0i64..70,
        overlap in proptest::option::of((0i64..60, 1i64..10)),
    ) {
        // consecutive intervals from day 0, the last one open; rate k = (k+1)/100
        let cuts: Vec<i64> = cuts.into_iter().collect();
        let mut bounds = vec![0];
        bounds.extend(&cuts);
        let iso = |d: i64| {
            let base = 20_454; // 2026-01-01 as days from 1970-01-01
            let (y, m, dd) = civil(base + d);
            format!("{y:04}-{m:02}-{dd:02}")
        };
        let mut rows: Vec<(i64, Option<i64>, String)> = bounds
            .iter()
            .enumerate()
            .map(|(k, from)| (*from, bounds.get(k + 1).copied(), format!("{}.000000", k + 1)))
            .collect();
        if let Some((start, len)) = overlap {
            rows.push((start, Some(start + len), "99.000000".into()));
        }
        let t: Vec<PropertyMap> = rows
            .iter()
            .map(|(f, u, r)| rate("EUR", r, Some("closing"), Some(&iso(*f)), u.map(iso).as_deref()))
            .collect();
        let hits: Vec<&String> = rows
            .iter()
            .filter(|(f, u, _)| *f <= day && u.is_none_or(|u| day < u))
            .map(|(_, _, r)| r)
            .collect();
        let at = format!("{}T12:00:00-05:00", iso(day));
        let got = run(&closing(), &[sale("1.00", "EUR", &at)], t);
        match hits.as_slice() {
            [one] => prop_assert_eq!(got.unwrap(), (*one).clone()),
            _ => prop_assert!(got.is_err(), "{} rows cover day {}, yet {:?}", hits.len(), day, got),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, rng_seed: proptest::test_runner::RngSeed::Fixed(20261213), ..ProptestConfig::default() })]
    /// Bounds are dates or instants (an hour of a day in -05:00); rows are timestamps (at :00 or
    /// :30, so a row can sit exactly on an instant bound) or dates. A date-only row against any
    /// instant bound of the pair is an error; otherwise exactly one covering rate, or an error.
    #[test]
    fn date_and_instant_bounds_match_the_reference(
        cuts in proptest::collection::btree_set(1i64..30, 1..5),
        kinds in proptest::collection::vec(proptest::option::of(0i64..24), 5),
        day in 0i64..35,
        at in proptest::option::of((0i64..24, prop_oneof![Just(0i64), Just(30i64)])),
    ) {
        let iso = |d: i64| {
            let (y, m, dd) = civil(20_454 + d);
            format!("{y:04}-{m:02}-{dd:02}")
        };
        // a bound: (day, Some(hour)) is an instant, (day, None) a date; bound 0 is a date
        let mut bounds: Vec<(i64, Option<i64>)> = vec![(0, None)];
        bounds.extend(cuts.iter().zip(&kinds).map(|(d, k)| (*d, *k)));
        let text = |(d, h): (i64, Option<i64>)| match h {
            None => iso(d),
            Some(h) => format!("{}T{h:02}:00:00-05:00", iso(d)),
        };
        let t: Vec<PropertyMap> = (0..bounds.len())
            .map(|k| {
                let end = bounds.get(k + 1).map(|b| text(*b));
                rate("EUR", &format!("{}.000000", k + 1), Some("closing"), Some(&text(bounds[k])), end.as_deref())
            })
            .collect();
        // the reference: minutes into the local day order a row against an instant bound
        let after = |(d, h): (i64, Option<i64>)| -> Option<bool> {
            match (h, at) {
                (None, _) => Some(day >= d),
                (Some(_), None) => None,
                (Some(h), Some((rh, rm))) => Some((day, rh * 60 + rm) >= (d, h * 60)),
            }
        };
        let mut placeable = true;
        let mut hits = Vec::new();
        for k in 0..bounds.len() {
            let started = after(bounds[k]);
            let ended = bounds.get(k + 1).map(|b| after(*b));
            match (started, ended) {
                (None, _) | (_, Some(None)) => placeable = false,
                (Some(s), e) => {
                    if s && !e.flatten().unwrap_or(false) {
                        hits.push(format!("{}.000000", k + 1));
                    }
                }
            }
        }
        let when = match at {
            Some((h, m)) => format!("{}T{h:02}:{m:02}:00-05:00", iso(day)),
            None => iso(day),
        };
        let got = run(&closing(), &[sale("1.00", "EUR", &when)], t);
        match (placeable, hits.as_slice()) {
            (true, [one]) => prop_assert_eq!(got.unwrap(), one.clone()),
            _ => prop_assert!(got.is_err(), "placeable {} hits {:?}, yet {:?}", placeable, hits, got),
        }
    }
}

fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
