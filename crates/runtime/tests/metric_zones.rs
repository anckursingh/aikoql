//! PR 10 C4: the runtime's zone database for `time_bucket`. It is bundled into the binary (never
//! the host's), says which tz release it is, and knows no zone it was not built with. The golden
//! values were computed independently with Python's zoneinfo over the same bucket rule.

#[path = "../../kernel/tests/ontology_shop/mod.rs"]
mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError, MetricRow, TimeZones};
use aikoql_kernel::{
    Aggregation, MetricExpr, OnEmpty, OntologyDef, PropertyMap, TimeSemantics, Value,
};
use aikoql_runtime::zones::BundledZones;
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

fn bucket(zone: &str, grain: &str, ts: &str) -> Result<String, EvalError> {
    let mut order = PropertyMap::new();
    order.insert("placed_at".into(), Value::Text(ts.into()));
    let row = MetricRow::from([("Order".to_string(), order)]);
    let env = EvalEnv {
        zones: Some(&BundledZones),
        ..EvalEnv::default()
    };
    evaluate(&bucket_def(zone, grain), "m", &[row], &env).map(|e| e.value.to_string())
}

#[test]
fn golden_buckets_in_real_zones() {
    for (zone, ts, hour, day) in [
        // +05:30 and +05:45: the local day turns at a half or three-quarter hour
        (
            "Asia/Kolkata",
            "2026-06-30T18:45:00Z",
            "2026-06-30T18:30:00Z",
            "2026-07-01",
        ),
        (
            "Asia/Kathmandu",
            "2026-01-01T18:10:00Z",
            "2026-01-01T17:15:00Z",
            "2026-01-01",
        ),
        (
            "Asia/Kathmandu",
            "2026-01-01T18:20:00Z",
            "2026-01-01T18:15:00Z",
            "2026-01-02",
        ),
        // Lord Howe moves by half an hour: 02:00 -> 02:30 in October, 02:00 -> 01:30 in April
        (
            "Australia/Lord_Howe",
            "2026-10-03T15:20:00Z",
            "2026-10-03T14:30:00Z",
            "2026-10-04",
        ),
        (
            "Australia/Lord_Howe",
            "2026-10-03T15:40:00Z",
            "2026-10-03T15:30:00Z",
            "2026-10-04",
        ),
        (
            "Australia/Lord_Howe",
            "2026-04-04T14:50:00Z",
            "2026-04-04T14:00:00Z",
            "2026-04-05",
        ),
        (
            "Australia/Lord_Howe",
            "2026-04-04T15:10:00Z",
            "2026-04-04T15:00:00Z",
            "2026-04-05",
        ),
        // New York: the repeated 01:00 hour is two buckets; the skipped 02:00 hour is none
        (
            "America/New_York",
            "2026-11-01T05:30:00Z",
            "2026-11-01T05:00:00Z",
            "2026-11-01",
        ),
        (
            "America/New_York",
            "2026-11-01T06:30:00Z",
            "2026-11-01T06:00:00Z",
            "2026-11-01",
        ),
        (
            "America/New_York",
            "2026-03-08T06:59:00Z",
            "2026-03-08T06:00:00Z",
            "2026-03-08",
        ),
        (
            "America/New_York",
            "2026-03-08T07:30:00Z",
            "2026-03-08T07:00:00Z",
            "2026-03-08",
        ),
        (
            "America/New_York",
            "1950-06-01T03:30:00Z",
            "1950-06-01T03:00:00Z",
            "1950-05-31",
        ),
        // POSIX sign: Etc/GMT+5 is five hours WEST
        (
            "Etc/GMT+5",
            "2026-01-01T03:00:00Z",
            "2026-01-01T03:00:00Z",
            "2025-12-31",
        ),
        // Samoa skipped 2011-12-30 entirely
        (
            "Pacific/Apia",
            "2011-12-30T10:30:00Z",
            "2011-12-30T10:00:00Z",
            "2011-12-31",
        ),
    ] {
        assert_eq!(bucket(zone, "hour", ts).unwrap(), hour, "{zone} {ts} hour");
        assert_eq!(bucket(zone, "day", ts).unwrap(), day, "{zone} {ts} day");
    }
    assert_eq!(
        bucket("Asia/Kolkata", "quarter", "2026-06-30T18:45:00Z").unwrap(),
        "2026-07-01"
    );
    assert_eq!(
        bucket("Asia/Kolkata", "week", "2026-06-30T18:45:00Z").unwrap(),
        "2026-06-29"
    );
}

#[test]
fn the_database_is_bundled_versioned_and_knows_only_real_zones() {
    let v = BundledZones.version();
    assert!(
        v.len() == 5
            && v[..4].bytes().all(|c| c.is_ascii_digit())
            && v.as_bytes()[4].is_ascii_lowercase(),
        "a tz release like 2025b, got {v:?}"
    );
    for unknown in [
        "Asia/Nowhere",
        "Mars/Olympus_Mons",
        "America/New_york",
        "Etc/GMT+15",
    ] {
        assert_eq!(BundledZones.offset_at(unknown, 0), None, "{unknown}");
        assert_eq!(
            bucket(unknown, "day", "2026-01-01T00:00:00Z"),
            Err(EvalError::UnknownZone(unknown.into()))
        );
    }
    // the host's TZ and TZDIR are never read
    assert_eq!(BundledZones.offset_at("Asia/Kolkata", 0), Some(19_800));
    assert_eq!(
        BundledZones.offset_at("UTC", i64::MIN),
        None,
        "out of range is unknown, not UTC"
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, rng_seed: proptest::test_runner::RngSeed::Fixed(0x7B0D), ..ProptestConfig::default() })]

    #[test]
    fn every_bucket_starts_at_or_before_its_time_and_is_its_own_bucket(
        zone in prop::sample::select(vec!["Asia/Kolkata", "Asia/Kathmandu", "Australia/Lord_Howe", "America/New_York", "Europe/Dublin", "Pacific/Chatham"]),
        t in -2_208_988_800i64..4_102_444_800, // 1900..2100
    ) {
        let text = |s: i64| {
            let (d, r) = (s.div_euclid(86_400), s.rem_euclid(86_400));
            let date = aikoql_kernel::knowledge::metric_eval::MetricValue::Date(d).to_string();
            format!("{date}T{:02}:{:02}:{:02}Z", r / 3600, r / 60 % 60, r % 60)
        };
        let secs = |s: &str| -> i64 {
            let d = &s[..10];
            let days = {
                let p: Vec<i64> = d.split('-').map(|x| x.parse().unwrap()).collect();
                let (y, m) = if p[1] <= 2 { (p[0] - 1, p[1] + 9) } else { (p[0], p[1] - 3) };
                let era = y.div_euclid(400);
                let yoe = y - era * 400;
                let doy = (153 * m + 2) / 5 + p[2] - 1;
                era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
            };
            let h: Vec<i64> = s[11..19].split(':').map(|x| x.parse().unwrap()).collect();
            days * 86_400 + h[0] * 3600 + h[1] * 60 + h[2]
        };
        let b = secs(&bucket(zone, "hour", &text(t)).unwrap());
        prop_assert!(b <= t && t - b < 3_600, "{} {} -> {}", zone, t, b);
        prop_assert_eq!(secs(&bucket(zone, "hour", &text(b)).unwrap()), b);
        // the day bucket is the local date of the time
        let day = bucket(zone, "day", &text(t)).unwrap();
        let off = i64::from(BundledZones.offset_at(zone, t).unwrap());
        prop_assert_eq!(day, text(t + off)[..10].to_string());
    }
}
