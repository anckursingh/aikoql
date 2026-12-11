//! PR 10 C4: `time_bucket(grain, ts)` in the metric's time zone. Date grains are the local
//! calendar date of the bucket's start (ISO weeks start on Monday); the hour grain is an
//! instant, and a bucket starts at every whole local hour and at every offset change, so a
//! repeated hour is two buckets and a bucket start is its own bucket. A zone name the zone
//! database does not know is an error, never UTC.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_eval::{
    evaluate, EvalEnv, EvalError, MetricRow, MetricValue, TimeZones,
};
use aikoql_kernel::{
    Aggregation, MetricExpr, OnEmpty, OntologyDef, PropertyMap, TimeSemantics, Value,
};
use ontology_shop::{agg, lit, metric, pref, prop, shop};
use proptest::prelude::*;

fn bucket_def(zone: &str, grain: &str) -> OntologyDef {
    let mut d = shop();
    let mut m = metric(
        "m",
        agg(
            AggFunc::Max,
            MetricExpr::Call {
                function: "time_bucket".into(),
                args: vec![lit(Literal::Text(grain.into())), prop("Order", "placed_at")],
            },
        ),
        Aggregation::NonAdditive,
    );
    m.time = Some(TimeSemantics {
        time: pref("Order", "placed_at"),
        timezone: zone.into(),
    });
    m.on_empty = Some(OnEmpty::Null);
    d.metrics.push(m);
    d
}

fn at(ts: &str) -> MetricRow {
    let mut order = PropertyMap::new();
    order.insert("placed_at".into(), Value::Text(ts.into()));
    MetricRow::from([("Order".to_string(), order)])
}

fn bucket_with(
    zones: Option<&dyn TimeZones>,
    zone: &str,
    grain: &str,
    ts: &str,
) -> Result<String, EvalError> {
    let env = EvalEnv {
        zones,
        ..EvalEnv::default()
    };
    evaluate(&bucket_def(zone, grain), "m", &[at(ts)], &env).map(|e| e.value.to_string())
}

fn bucket(zone: &str, grain: &str, ts: &str) -> String {
    bucket_with(Some(&Fake), zone, grain, ts).unwrap_or_else(|e| panic!("{zone} {grain} {ts}: {e}"))
}

/// A zone database with two made-up zones around `SHIFT`: `Test/Back` goes from +11:00 to
/// +10:30 (a half-hour repeated), `Test/Gap` from +10:30 to +11:00 (a half-hour skipped).
struct Fake;
const SHIFT: i64 = 1_775_314_800; // 2026-04-04T15:00:00Z
impl TimeZones for Fake {
    fn offset_at(&self, zone: &str, utc: i64) -> Option<i32> {
        let (before, after) = match zone {
            "Test/Back" => (39_600, 37_800),
            "Test/Gap" => (37_800, 39_600),
            _ => return None,
        };
        Some(if utc < SHIFT { before } else { after })
    }
    fn version(&self) -> &str {
        "fake"
    }
}

#[test]
fn a_fixed_offset_moves_the_bucket_across_midnight_and_the_year() {
    // 2026-12-31T19:00Z is 2027-01-01T00:30 at +05:30, a Friday
    let ts = "2026-12-31T19:00:00Z";
    for (grain, want) in [
        ("day", "2027-01-01"),
        ("week", "2026-12-28"),
        ("month", "2027-01-01"),
        ("quarter", "2027-01-01"),
        ("year", "2027-01-01"),
        ("hour", "2026-12-31T18:30:00Z"),
    ] {
        assert_eq!(bucket("+05:30", grain, ts), want, "{grain}");
    }
    assert_eq!(bucket("UTC", "day", ts), "2026-12-31");
    assert_eq!(bucket("-12:00", "day", ts), "2026-12-31");
    assert_eq!(
        bucket("+14:00", "day", "2026-12-31T10:00:00Z"),
        "2027-01-01"
    );
}

#[test]
fn leap_days_and_dates_before_1970_bucket_by_the_calendar() {
    for (grain, want) in [
        ("day", "2024-02-29"),
        ("week", "2024-02-26"),
        ("month", "2024-02-01"),
        ("quarter", "2024-01-01"),
        ("year", "2024-01-01"),
    ] {
        assert_eq!(
            bucket("UTC", grain, "2024-02-29T23:59:59.999Z"),
            want,
            "{grain}"
        );
    }
    // 1969-12-31T00:30Z is 1969-12-30T23:30 at -01:00, a Tuesday
    let ts = "1969-12-31T00:30:00Z";
    assert_eq!(bucket("-01:00", "day", ts), "1969-12-30");
    assert_eq!(bucket("-01:00", "week", ts), "1969-12-29");
    assert_eq!(bucket("-01:00", "month", ts), "1969-12-01");
    assert_eq!(bucket("-01:00", "hour", ts), "1969-12-31T00:00:00Z");
    assert_eq!(bucket("UTC", "year", "1600-02-29T00:00:00Z"), "1600-01-01");
}

#[test]
fn an_offset_change_starts_a_bucket() {
    // Test/Back: 01:00-02:00 at +11:00 (14:00Z-15:00Z), then 01:30-02:00 again at +10:30
    assert_eq!(
        bucket("Test/Back", "hour", "2026-04-04T14:50:00Z"),
        "2026-04-04T14:00:00Z"
    );
    assert_eq!(
        bucket("Test/Back", "hour", "2026-04-04T15:10:00Z"),
        "2026-04-04T15:00:00Z"
    );
    assert_eq!(
        bucket("Test/Back", "hour", "2026-04-04T15:40:00Z"),
        "2026-04-04T15:30:00Z"
    );
    // Test/Gap: 01:59 at +10:30, then 02:30 at +11:00; 02:00-02:30 never happens
    assert_eq!(
        bucket("Test/Gap", "hour", "2026-04-04T14:59:00Z"),
        "2026-04-04T14:30:00Z"
    );
    assert_eq!(
        bucket("Test/Gap", "hour", "2026-04-04T15:10:00Z"),
        "2026-04-04T15:00:00Z"
    );
    assert_eq!(
        bucket("Test/Gap", "hour", "2026-04-04T15:40:00Z"),
        "2026-04-04T15:00:00Z"
    );
    assert_eq!(
        bucket("Test/Gap", "day", "2026-04-04T15:40:00Z"),
        "2026-04-05"
    );
}

#[test]
fn a_zone_the_database_does_not_know_is_an_error_never_utc() {
    let ts = "2026-01-01T00:00:00Z";
    for zones in [None, Some(&Fake as &dyn TimeZones)] {
        assert_eq!(
            bucket_with(zones, "Asia/Nowhere", "day", ts),
            Err(EvalError::UnknownZone("Asia/Nowhere".into()))
        );
    }
    // no database at all: a fixed offset still works, a named zone does not
    assert_eq!(
        bucket_with(None, "+05:45", "day", "2026-01-01T18:20:00Z").unwrap(),
        "2026-01-02"
    );
    // not a zone name at all: the checker refuses it, so it never runs
    for bad in [
        "",
        "../etc/localtime",
        "+15:00",
        "05:30",
        "Asia",
        "Asia/Kol kata",
        "+14:30",
        "-14:01",
        "+14:59",
    ] {
        assert!(
            matches!(
                bucket_with(Some(&Fake), bad, "day", ts),
                Err(EvalError::NotChecked(_))
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn a_null_or_unreadable_time_is_null_or_refused() {
    let env = EvalEnv {
        zones: Some(&Fake),
        ..EvalEnv::default()
    };
    let mut row = at("x");
    row.get_mut("Order")
        .unwrap()
        .insert("placed_at".into(), Value::Null);
    let v = evaluate(&bucket_def("UTC", "day"), "m", &[row], &env)
        .unwrap()
        .value;
    assert_eq!(v, MetricValue::Null);
    assert!(matches!(
        evaluate(&bucket_def("UTC", "day"), "m", &[at("2026-01-01")], &env),
        Err(EvalError::Decode { .. })
    ));
}

fn instant(s: &str) -> i64 {
    // seconds of a bucket text the evaluator printed
    let v = evaluate(
        &{
            let mut d = shop();
            let mut m = metric(
                "m",
                agg(AggFunc::Max, prop("Order", "placed_at")),
                Aggregation::NonAdditive,
            );
            m.on_empty = Some(OnEmpty::Null);
            d.metrics.push(m);
            d
        },
        "m",
        &[at(s)],
        &EvalEnv::default(),
    )
    .unwrap()
    .value;
    match v {
        MetricValue::Timestamp(t) => t.secs,
        v => panic!("{v:?}"),
    }
}

fn text_of(secs: i64) -> String {
    let (d, s) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // via the evaluator's own date printing
    let v = MetricValue::Date(d).to_string();
    format!("{v}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, rng_seed: proptest::test_runner::RngSeed::Fixed(0x7B0C), ..ProptestConfig::default() })]

    #[test]
    fn an_hour_bucket_starts_at_or_before_its_time_and_is_its_own_bucket(
        zone in prop::sample::select(vec!["Test/Back", "Test/Gap", "UTC", "+05:45", "-09:30"]),
        dt in -7_200i64..7_200,
        dt2 in 0i64..7_200,
    ) {
        let t = SHIFT + dt;
        let b = instant(&bucket(zone, "hour", &text_of(t)));
        prop_assert!(b <= t && t - b < 3_600, "{zone} {t} -> {b}");
        prop_assert_eq!(instant(&bucket(zone, "hour", &text_of(b))), b);
        let b2 = instant(&bucket(zone, "hour", &text_of(t + dt2)));
        prop_assert!(b <= b2, "monotone");
    }
}
