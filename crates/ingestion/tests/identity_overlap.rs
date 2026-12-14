//! PR 12 C2 (AIKOQL-007): the cross-source identity measurement — Jaccard × informativeness with
//! the coincidence gates. A shared code list scores high, partial overlap scores mid-range, and
//! coincidental vocabularies score exactly zero.

use aikoql_ingestion::identity_overlap::{overlap, ColumnSummary};

fn list(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn col<'a>(
    code_list: &'a [String],
    null_ratio: f64,
    distinct: u64,
    uniqueness: Option<f64>,
) -> ColumnSummary<'a> {
    ColumnSummary {
        code_list,
        null_ratio,
        distinct,
        uniqueness,
    }
}

#[test]
fn a_shared_digit_code_list_scores_high() {
    // the lgd/udyam shape: two district-code lists sharing most of their values
    let lgd = list(&["101", "102", "103", "104", "105", "106", "107", "108"]);
    let udyam = list(&["102", "103", "104", "105", "106", "107", "108", "109"]);
    let o = overlap(
        &col(&lgd, 0.05, 8, Some(1.0)),
        &col(&udyam, 0.05, 8, Some(1.0)),
    );
    assert_eq!(o.shared, 7);
    assert!(o.jaccard > 0.7, "jaccard {o:?}");
    assert!(o.score > 0.4, "a shared code list scores high: {o:?}");
}

#[test]
fn partial_overlap_scores_mid_range_without_inflation() {
    let a = list(&["201", "202", "203", "204", "205", "206", "207", "208"]);
    let b = list(&["201", "202", "203", "999", "998", "997", "996", "995"]);
    let o = overlap(&col(&a, 0.1, 8, Some(1.0)), &col(&b, 0.1, 8, Some(1.0)));
    assert_eq!(o.shared, 3);
    assert!(o.score > 0.0, "partial overlap is still a proposal: {o:?}");
    assert!(
        o.score < 0.4,
        "partial overlap never inflates to high: {o:?}"
    );
}

#[test]
fn coincidental_vocabularies_score_zero() {
    // a stop-set vocabulary, however overlapping, is not an identity
    let sex_a = list(&["m", "f", "x"]);
    let sex_b = list(&["m", "f", "y", "n"]);
    assert_eq!(
        overlap(
            &col(&sex_a, 0.2, 3, Some(0.5)),
            &col(&sex_b, 0.2, 4, Some(0.5))
        )
        .score,
        0.0
    );
    // alphabetic-only short words are names, not codes
    let colors = list(&["red", "blue", "green"]);
    let statuses = list(&["red", "blue", "amber", "green"]);
    assert_eq!(
        overlap(
            &col(&colors, 0.1, 3, Some(1.0)),
            &col(&statuses, 0.1, 4, Some(1.0))
        )
        .score,
        0.0
    );
    // fewer than three shared values is coincidence
    let two = list(&["301", "302", "303", "304"]);
    let other = list(&["301", "302", "305", "306"]);
    assert_eq!(
        overlap(
            &col(&two, 0.1, 4, Some(1.0)),
            &col(&other, 0.1, 4, Some(1.0))
        )
        .score,
        0.0
    );
    // a null rate past half on either side is not a code list
    let nulls = list(&["401", "402", "403", "404"]);
    let full = list(&["401", "402", "403", "405"]);
    assert_eq!(
        overlap(
            &col(&nulls, 0.6, 4, Some(1.0)),
            &col(&full, 0.05, 4, Some(1.0))
        )
        .score,
        0.0
    );
}

#[test]
fn a_single_character_vocabulary_is_coincidence_too() {
    let a = list(&["0", "1", "2", "x"]);
    let b = list(&["0", "1", "2", "y"]);
    assert_eq!(
        overlap(&col(&a, 0.1, 4, Some(1.0)), &col(&b, 0.1, 4, Some(1.0))).score,
        0.0,
        "a 0/1/2 vocabulary is not an identity"
    );
}

#[test]
fn forged_statistics_never_inflate_the_score() {
    // a forged distinct=3 over lists of 100 values sharing 3: the Jaccard comes from the lists
    let a: Vec<String> = (0..100).map(|i| format!("v{i:03}")).collect();
    let b: Vec<String> = (0..100).map(|i| format!("v{i:03}")).collect();
    let ca = ColumnSummary {
        code_list: &a,
        null_ratio: 0.0,
        distinct: 3,
        uniqueness: Some(1.0),
    };
    let cb = ColumnSummary {
        code_list: &b,
        null_ratio: 0.0,
        distinct: 3,
        uniqueness: Some(1.0),
    };
    let o = overlap(&ca, &cb);
    // the Jaccard comes from the lists, so the forged distinct changes nothing
    let honest = overlap(
        &ColumnSummary {
            code_list: &a,
            null_ratio: 0.0,
            distinct: 100,
            uniqueness: Some(1.0),
        },
        &ColumnSummary {
            code_list: &b,
            null_ratio: 0.0,
            distinct: 100,
            uniqueness: Some(1.0),
        },
    );
    assert_eq!(
        o.jaccard, honest.jaccard,
        "a forged distinct never inflates: {o:?}"
    );
    assert_eq!(
        o.score, honest.score,
        "a forged distinct never inflates: {o:?}"
    );
    // duplicate list entries count once
    let dup = list(&["301", "302", "303", "301", "302", "303"]);
    let other = list(&["301", "302", "303", "304"]);
    let o = overlap(
        &ColumnSummary {
            code_list: &dup,
            null_ratio: 0.0,
            distinct: 6,
            uniqueness: Some(1.0),
        },
        &col(&other, 0.0, 4, Some(1.0)),
    );
    assert_eq!(
        o.shared, 3,
        "duplicates never inflate the shared set: {o:?}"
    );
    // a non-finite uniqueness scores zero, never NaN
    let o = overlap(
        &ColumnSummary {
            code_list: &other,
            null_ratio: 0.0,
            distinct: 4,
            uniqueness: Some(f64::NAN),
        },
        &ColumnSummary {
            code_list: &other,
            null_ratio: 0.0,
            distinct: 4,
            uniqueness: Some(f64::NAN),
        },
    );
    assert_eq!(o.score, 0.0, "NaN never scores: {o:?}");
}

#[test]
fn a_null_rate_on_the_b_side_gates_too() {
    let a = list(&["501", "502", "503", "504"]);
    let b = list(&["501", "502", "503", "505"]);
    assert_eq!(
        overlap(&col(&a, 0.05, 4, Some(1.0)), &col(&b, 0.6, 4, Some(1.0))).score,
        0.0,
        "the b side's null rate gates"
    );
}

#[test]
fn hostile_ratios_and_extreme_stats_score_zero_never_nan() {
    let a = list(&["601", "602", "603", "604"]);
    let b = list(&["601", "602", "603", "605"]);
    // a negative null ratio is not a code list
    assert_eq!(
        overlap(&col(&a, -1.0, 4, Some(1.0)), &col(&b, 0.05, 4, Some(1.0))).score,
        0.0
    );
    // infinite uniqueness zeroes, never NaN
    let o = overlap(
        &ColumnSummary {
            code_list: &a,
            null_ratio: 0.0,
            distinct: 4,
            uniqueness: Some(f64::INFINITY),
        },
        &col(&b, 0.0, 4, Some(1.0)),
    );
    assert_eq!(o.score, 0.0, "{o:?}");
}
