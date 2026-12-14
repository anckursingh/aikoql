//! Statistics over one column's sampled values: exact over the sample, never a raw value unless the column
//! is revealed, and patterns that are shapes, not text.

use aikoql_ingestion::{profile_values, Unknown, ValueCount};

fn col(v: &[Option<&str>]) -> Vec<Option<String>> {
    v.iter().map(|x| x.map(String::from)).collect()
}

#[test]
fn counts_nulls_distinct_and_uniqueness_over_the_sample() {
    let v = col(&[Some("a"), Some("b"), Some("a"), None, Some("c")]);
    let p = profile_values(&v, false);
    assert_eq!(p.samples, 5);
    assert_eq!(p.presence_ratio, Some(1.0));
    assert_eq!(p.null_ratio, Some(0.2));
    assert_eq!(p.distinct, Some(3));
    assert_eq!(p.uniqueness, Some(0.75));
    assert!(p.method.is_none(), "the caller names the method");
}

#[test]
fn an_empty_sample_measures_nothing_and_says_so() {
    let p = profile_values(&[], false);
    assert_eq!(p.samples, 0);
    assert!(p.presence_ratio.is_none() && p.null_ratio.is_none() && p.distinct.is_none());
    for stat in [
        "presence_ratio",
        "null_ratio",
        "distinct",
        "uniqueness",
        "patterns",
    ] {
        assert_eq!(
            p.unknown.get(stat),
            Some(&Unknown::Unsupported),
            "{stat}: {:?}",
            p.unknown
        );
    }
    let nulls = profile_values(&col(&[None, None]), false);
    assert_eq!((nulls.null_ratio, nulls.distinct), (Some(1.0), Some(0)));
    assert!(nulls.uniqueness.is_none() && nulls.unknown.contains_key("uniqueness"));
}

#[test]
fn raw_values_appear_only_for_a_revealed_column() {
    let v = col(&[Some("10"), Some("2"), Some("30"), Some("2"), Some("7")]);
    let hidden = profile_values(&v, false);
    for stat in ["min", "max", "quantiles", "top_k"] {
        assert_eq!(hidden.unknown.get(stat), Some(&Unknown::Privacy), "{stat}");
    }
    assert!(
        hidden.min.is_none()
            && hidden.max.is_none()
            && hidden.quantiles.is_none()
            && hidden.top_k.is_none()
    );
    let shown = profile_values(&v, true);
    // numbers compare as numbers, not text: "10" > "7"
    assert_eq!(
        (shown.min.as_deref(), shown.max.as_deref()),
        (Some("2"), Some("30"))
    );
    assert_eq!(
        shown.quantiles,
        Some(vec!["2".into(), "7".into(), "10".into()])
    );
    assert_eq!(
        shown.top_k.as_ref().unwrap()[0],
        ValueCount {
            value: "2".into(),
            count: 2
        }
    );
    assert!(!shown.unknown.contains_key("min"));
}

#[test]
fn patterns_are_masked_shapes_with_counts() {
    let v = col(&[
        Some("AB-1234"),
        Some("CD-5678"),
        Some("x@y.io"),
        None,
        Some("Zz 9"),
    ]);
    let p = profile_values(&v, false);
    let pats = p.patterns.unwrap();
    assert_eq!(
        pats[0],
        ValueCount {
            value: "A-9".into(),
            count: 2
        }
    );
    assert!(pats.iter().any(|c| c.value == "a@a.a"));
    assert!(pats.iter().any(|c| c.value == "Aa 9"));
}

#[test]
fn a_value_of_punctuation_alone_is_never_its_own_pattern() {
    // collapsed, "--" would be "-": the value itself. Punctuation is kept only between class characters
    let v = col(&[
        Some("--"),
        Some("***"),
        Some("-"),
        Some(" "),
        Some("AB-1"),
        Some(""),
    ]);
    let pats = profile_values(&v, false).patterns.unwrap();
    // an empty value holds no character to reveal: its shape stays empty
    assert_eq!(
        pats,
        vec![
            ValueCount {
                value: "?".into(),
                count: 4
            },
            ValueCount {
                value: "".into(),
                count: 1
            },
            ValueCount {
                value: "A-9".into(),
                count: 1
            },
        ]
    );
}

#[test]
fn outliers_are_counted_for_numbers_only() {
    let mut nums: Vec<Option<String>> = (1..=40).map(|i| Some(i.to_string())).collect();
    nums.push(Some("100000".into()));
    assert_eq!(profile_values(&nums, false).outliers, Some(1));
    let text = profile_values(&col(&[Some("a"), Some("b")]), false);
    assert!(text.outliers.is_none());
    assert_eq!(text.unknown.get("outliers"), Some(&Unknown::Unsupported));
    // NaN and infinities are not numbers to measure: the column is not numeric
    let odd = profile_values(&col(&[Some("1"), Some("NaN"), Some("inf")]), true);
    assert!(odd.outliers.is_none());
}

/// A small deterministic generator, so a failure names its seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn a_pattern_never_holds_a_character_of_a_source_value() {
    let pool: Vec<char> = "aZ09é漢字٣🙂 -_.@:/\\\"'`;\n\t\u{0}\u{202e}ẞﬁ"
        .chars()
        .collect();
    for seed in 1..=2_000u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let values: Vec<Option<String>> = (0..1 + r.next() % 8)
            .map(|_| {
                (!r.next().is_multiple_of(5)).then(|| {
                    (0..r.next() % 300)
                        .map(|_| pool[(r.next() % pool.len() as u64) as usize])
                        .collect()
                })
            })
            .collect();
        let p = profile_values(&values, false);
        for c in p.patterns.iter().flatten() {
            assert!(c.value.chars().count() <= 32, "seed {seed}: {:?}", c.value);
            // punctuation alone could be the value itself
            assert!(
                c.value.is_empty() || c.value.contains(['A', 'a', '9', '?']),
                "seed {seed}: pattern {:?} is punctuation alone",
                c.value
            );
            for ch in c.value.chars() {
                let shape =
                    matches!(ch, 'A' | 'a' | '9' | '?') || (ch.is_ascii_punctuation() || ch == ' ');
                assert!(shape, "seed {seed}: pattern {:?} holds {ch:?}", c.value);
            }
        }
        assert!(
            p.patterns.as_ref().is_none_or(|v| v.len() <= 5),
            "seed {seed}"
        );
        // nothing of the values reaches anything but a revealed field
        let json = serde_json::to_string(&p).unwrap();
        // (a value already spelled in the mask alphabet, such as "a9a", is its own shape)
        let telling = |v: &&String| {
            v.chars().filter(|c| c.is_alphanumeric()).count() >= 3
                && v.chars().any(|c| c.is_alphanumeric() && !"Aa9".contains(c))
        };
        for v in values.iter().flatten().filter(telling) {
            assert!(!json.contains(v.as_str()), "seed {seed}: {v:?} leaked");
        }
    }
}

/// R1 (PR 12): a revealed low-cardinality column keeps its distinct values as the code list the
/// cross-source identity measurement compares; every bound skips the column with a recorded
/// reason, and an unrevealed column keeps no raw values at all.
#[test]
fn a_revealed_low_cardinality_column_keeps_its_code_list_and_bounds_skip_the_rest() {
    let v = col(&[Some("IN"), Some("EU"), Some("IN"), Some("US"), None]);
    let p = profile_values(&v, true);
    assert_eq!(
        p.code_list.as_deref(),
        Some(&["EU".to_string(), "IN".to_string(), "US".to_string()][..]),
        "sorted distinct values"
    );
    // unrevealed: no code list, and the reason says privacy
    let hidden = profile_values(&v, false);
    assert_eq!(hidden.code_list, None);
    assert_eq!(hidden.unknown.get("code_list"), Some(&Unknown::Privacy));
    // past the distinct bound: no values stored, the reason says so
    let many: Vec<Option<String>> = (0..=200).map(|i| Some(format!("v{i:03}"))).collect();
    let p = profile_values(&many, true);
    assert_eq!(p.code_list, None);
    assert_eq!(p.unknown.get("code_list"), Some(&Unknown::TooLarge));
    // one 65-byte value skips the whole column, never truncates
    let long = col(&[Some("a"), Some(&"x".repeat(65))]);
    let p = profile_values(&long, true);
    assert_eq!(p.code_list, None);
    assert_eq!(p.unknown.get("code_list"), Some(&Unknown::TooLarge));
    // all null: nothing to list
    let nulls = profile_values(&col(&[None, None]), true);
    assert_eq!(
        nulls.unknown.get("code_list"),
        Some(&Unknown::Unsupported)
    );
}
