//! PR 10 C1: the metric decimal. A scaled 128-bit integer of at most 38 digits; every operation is
//! exact or rounds half away from zero to a stated scale, and anything that does not fit is an
//! error, never a wrapped or rounded-through-f64 value. num-bigint is the exact reference.

use aikoql_kernel::knowledge::decimal::{Decimal, DecimalError, DecimalSum};
use num_bigint::BigInt;
use proptest::prelude::*;

fn d(s: &str) -> Decimal {
    Decimal::parse(s).unwrap_or_else(|e| panic!("{s}: {e:?}"))
}

// ---- reference --------------------------------------------------------------------------------

/// `(mantissa, scale)` of a canonical decimal text.
fn big(s: &str) -> (BigInt, u32) {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    (format!("{int}{frac}").parse().unwrap(), frac.len() as u32)
}

fn pow10(k: u32) -> BigInt {
    BigInt::from(10u8).pow(k)
}

/// `n / 10^k` rounded half away from zero.
fn round_div(n: &BigInt, den: &BigInt) -> BigInt {
    use num_bigint::Sign::Minus;
    let (q, r) = (n / den, n % den);
    let (r2, d) = (
        BigInt::from(2u8) * BigInt::from(r.magnitude().clone()),
        BigInt::from(den.magnitude().clone()),
    );
    if r2 < d {
        q
    } else if (n.sign() == Minus) != (den.sign() == Minus) {
        q - 1
    } else {
        q + 1
    }
}

fn text(m: &BigInt, scale: u32) -> String {
    let neg = m.sign() == num_bigint::Sign::Minus;
    let digits = m.magnitude().to_string();
    let digits = format!("{digits:0>width$}", width = scale as usize + 1);
    let (i, f) = digits.split_at(digits.len() - scale as usize);
    let body = if scale == 0 {
        i.to_string()
    } else {
        format!("{i}.{f}")
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

fn fits(m: &BigInt) -> bool {
    m.magnitude() < pow10(38).magnitude()
}

// ---- golden -----------------------------------------------------------------------------------

#[test]
fn text_round_trips_and_keeps_its_scale() {
    for s in [
        "0",
        "1",
        "-1",
        "0.10",
        "-0.001",
        "123.4500",
        "99999999999999999999999999999999999999",
    ] {
        assert_eq!(d(s).to_string(), s);
    }
    assert_eq!(d("-0").to_string(), "0", "negative zero is zero");
    assert_eq!(d("-0.00").to_string(), "0.00");
    assert_eq!(d("007.5").to_string(), "7.5");
    assert_eq!(d("1.50").scale(), 2);
}

#[test]
fn anything_but_plain_ascii_digits_is_refused() {
    for s in [
        "", "-", ".", "1.", ".5", "+1", " 1", "1 ", "1e5", "1E5", "0x10", "1_000", "１２", "1.2.3",
        "--1", "NaN", "inf", "1,5",
    ] {
        assert_eq!(Decimal::parse(s), Err(DecimalError::Malformed), "{s:?}");
    }
}

#[test]
fn more_than_38_digits_is_an_overflow_even_with_leading_zeros_gone() {
    assert_eq!(Decimal::parse(&"9".repeat(39)), Err(DecimalError::Overflow));
    assert_eq!(
        Decimal::parse(&format!("0.{}", "1".repeat(39))),
        Err(DecimalError::Overflow)
    );
    assert!(Decimal::parse(&format!("000{}", "9".repeat(38))).is_ok());
}

#[test]
fn a_huge_text_is_refused_without_reading_it_all() {
    let s = "1".repeat(100_000);
    let t = std::time::Instant::now();
    assert_eq!(Decimal::parse(&s), Err(DecimalError::Overflow));
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn rounding_is_half_away_from_zero() {
    for (s, scale, want) in [
        ("2.5", 0, "3"),
        ("-2.5", 0, "-3"),
        ("2.4999", 0, "2"),
        ("0.125", 2, "0.13"),
        ("-0.125", 2, "-0.13"),
        ("1.005", 2, "1.01"),
        ("-0.4", 0, "0"),
        ("7", 3, "7.000"),
    ] {
        assert_eq!(
            d(s).rescale(scale).unwrap().to_string(),
            want,
            "{s} at {scale}"
        );
    }
}

#[test]
fn arithmetic_is_exact_and_an_overflow_is_an_error() {
    assert_eq!(d("0.1").add(&d("0.2")).unwrap().to_string(), "0.3");
    assert_eq!(d("1.10").sub(&d("2.205")).unwrap().to_string(), "-1.105");
    assert_eq!(d("1.5").mul(&d("-2.25")).unwrap().to_string(), "-3.375");
    assert_eq!(d("1").div(&d("3"), 6).unwrap().to_string(), "0.333333");
    assert_eq!(d("2").div(&d("3"), 6).unwrap().to_string(), "0.666667");
    assert_eq!(d("-2").div(&d("3"), 0).unwrap().to_string(), "-1");
    assert_eq!(d("1").div(&d("0"), 6), Err(DecimalError::DivisionByZero));
    let max = d(&"9".repeat(38));
    assert_eq!(max.add(&d("1")), Err(DecimalError::Overflow));
    assert_eq!(max.mul(&d("10")), Err(DecimalError::Overflow));
    assert_eq!(d("1").div(&d("0.000001"), 33), Err(DecimalError::Overflow));
    assert_eq!(
        d(&format!("0.{}", "1".repeat(20))).mul(&d(&format!("0.{}", "1".repeat(20)))),
        Err(DecimalError::Overflow),
        "a scale past 38"
    );
}

#[test]
fn fit_rounds_to_the_scale_then_checks_the_precision() {
    assert_eq!(d("123.456").fit(5, 2).unwrap().to_string(), "123.46");
    assert_eq!(
        d("999.995").fit(5, 2),
        Err(DecimalError::Overflow),
        "rounds to 1000.00"
    );
    assert_eq!(d("-12.3").fit(3, 1).unwrap().to_string(), "-12.3");
}

#[test]
fn equal_values_compare_equal_and_share_a_key_whatever_their_scale() {
    assert_eq!(d("1.50").cmp(&d("1.5")), std::cmp::Ordering::Equal);
    assert_eq!(d("1.50").key(), d("1.5").key());
    assert_eq!(d("0.00").key(), d("-0").key());
    assert_ne!(d("1.5").key(), d("15").key());
    assert_eq!(d("-1").cmp(&d("0.5")), std::cmp::Ordering::Less);
    assert_eq!(
        d(&"9".repeat(38)).cmp(&d(&format!("0.{}", "9".repeat(38)))),
        std::cmp::Ordering::Greater
    );
}

#[test]
fn a_float_reads_as_its_shortest_text() {
    assert_eq!(Decimal::from_f64(0.1).unwrap().to_string(), "0.1");
    assert_eq!(
        Decimal::from_f64(-1234.5678).unwrap().to_string(),
        "-1234.5678"
    );
    assert_eq!(Decimal::from_f64(3.0).unwrap().to_string(), "3");
    assert_eq!(Decimal::from_f64(-0.0).unwrap().to_string(), "0");
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(Decimal::from_f64(bad), Err(DecimalError::Malformed));
    }
    assert_eq!(Decimal::from_f64(1e300), Err(DecimalError::Overflow));
}

// ---- properties against the reference -------------------------------------------------------

fn decimal_text() -> impl Strategy<Value = String> {
    (any::<bool>(), 1usize..=20, 0usize..=18)
        .prop_flat_map(|(neg, i, f)| {
            (
                Just(neg),
                proptest::string::string_regex(&format!("[0-9]{{{i}}}")).unwrap(),
                proptest::string::string_regex(&format!("[0-9]{{{f}}}")).unwrap(),
            )
        })
        .prop_map(|(neg, i, f)| {
            let body = if f.is_empty() { i } else { format!("{i}.{f}") };
            if neg {
                format!("-{body}")
            } else {
                body
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, rng_seed: proptest::test_runner::RngSeed::Fixed(0xDEC1), ..ProptestConfig::default() })]

    #[test]
    fn every_operation_matches_exact_arithmetic(a in decimal_text(), b in decimal_text(), scale in 0u32..=20) {
        let (x, y) = (d(&a), d(&b));
        let ((ma, sa), (mb, sb)) = (big(&x.to_string()), big(&y.to_string()));
        let s = sa.max(sb);
        let (aa, bb) = (&ma * pow10(s - sa), &mb * pow10(s - sb));
        let sum = &aa + &bb;
        prop_assert_eq!(x.add(&y).map(|v| v.to_string()), if fits(&sum) { Ok(text(&sum, s)) } else { Err(DecimalError::Overflow) });
        let diff = &aa - &bb;
        prop_assert_eq!(x.sub(&y).map(|v| v.to_string()), if fits(&diff) { Ok(text(&diff, s)) } else { Err(DecimalError::Overflow) });
        let prod = &ma * &mb;
        let want = if sa + sb > 38 || !fits(&prod) { Err(DecimalError::Overflow) } else { Ok(text(&prod, sa + sb)) };
        prop_assert_eq!(x.mul(&y).map(|v| v.to_string()), want);
        // a * b at `scale`: the exact product, padded or rounded half away from zero
        let ps = sa + sb;
        let at = if scale >= ps { &prod * pow10(scale - ps) } else { round_div(&prod, &pow10(ps - scale)) };
        prop_assert_eq!(x.mul_at(&y, scale).map(|v| v.to_string()), if fits(&at) { Ok(text(&at, scale)) } else { Err(DecimalError::Overflow) });
        // a / b at `scale`: round(ma * 10^(scale + sb - sa) / mb)
        let got = x.div(&y, scale).map(|v| v.to_string());
        if mb == BigInt::from(0) {
            prop_assert_eq!(got, Err(DecimalError::DivisionByZero));
        } else {
            let e = scale as i64 + sb as i64 - sa as i64;
            let q = if e >= 0 { round_div(&(&ma * pow10(e as u32)), &mb) } else { round_div(&ma, &(&mb * pow10((-e) as u32))) };
            prop_assert_eq!(got, if fits(&q) { Ok(text(&q, scale)) } else { Err(DecimalError::Overflow) });
        }
        // rescale
        let r = if scale >= sa { Some(&ma * pow10(scale - sa)) } else { Some(round_div(&ma, &pow10(sa - scale))) }.unwrap();
        prop_assert_eq!(x.rescale(scale).map(|v| v.to_string()), if fits(&r) { Ok(text(&r, scale)) } else { Err(DecimalError::Overflow) });
        // order agrees with the exact values
        prop_assert_eq!(x.cmp(&y), aa.cmp(&bb));
        prop_assert_eq!(x.key() == y.key(), aa == bb);
    }

    #[test]
    fn a_shortest_float_text_reads_back_to_the_same_float(f in proptest::num::f64::NORMAL | proptest::num::f64::ZERO) {
        if let Ok(v) = Decimal::from_f64(f) {
            prop_assert_eq!(v.to_string().parse::<f64>().unwrap(), f);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, rng_seed: proptest::test_runner::RngSeed::Fixed(0x5E4), ..ProptestConfig::default() })]

    /// PR #74 review follow-up: a running sum is the exact total at the largest scale, or an
    /// overflow when that total does not fit 38 digits — in every order of its terms.
    #[test]
    fn a_running_sum_is_exact_and_order_free(terms in proptest::collection::vec(decimal_text(), 1..6), turn in 0usize..6) {
        let xs: Vec<Decimal> = terms.iter().map(|t| d(t)).collect();
        let s = xs.iter().map(|x| big(&x.to_string()).1).max().unwrap();
        let exact: BigInt = xs.iter().map(|x| { let (m, sx) = big(&x.to_string()); m * pow10(s - sx) }).sum();
        let want = if fits(&exact) { Ok(text(&exact, s)) } else { Err(DecimalError::Overflow) };
        let total = |order: &[Decimal]| {
            let mut acc = DecimalSum::default();
            for x in order { acc.add(x); }
            acc.total().map(|v| v.to_string())
        };
        let mut turned = xs.clone();
        turned.rotate_left(turn % xs.len());
        let mut back = xs.clone();
        back.reverse();
        prop_assert_eq!(total(&xs), want.clone());
        prop_assert_eq!(total(&turned), want.clone());
        prop_assert_eq!(total(&back), want);
    }
}
