//! PR 12 C2 (AIKOQL-007): the cross-source identity measurement — Jaccard × informativeness with
//! the coincidence gates. A shared code list scores high, partial overlap scores mid-range, and
//! coincidental vocabularies score exactly zero.

use aikoql_ingestion::identity_overlap::{overlap, ColumnSummary};

fn list(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn col<'a>(code_list: &'a [String], null_ratio: f64, distinct: u64, uniqueness: Option<f64>) -> ColumnSummary<'a> {
    ColumnSummary { code_list, null_ratio, distinct, uniqueness }
}

#[test]
fn a_shared_digit_code_list_scores_high() {
    // the lgd/udyam shape: two district-code lists sharing most of their values
    let lgd = list(&["101", "102", "103", "104", "105", "106", "107", "108"]);
    let udyam = list(&["102", "103", "104", "105", "106", "107", "108", "109"]);
    let o = overlap(&col(&lgd, 0.05, 8, Some(1.0)), &col(&udyam, 0.05, 8, Some(1.0)));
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
    assert!(o.score < 0.4, "partial overlap never inflates to high: {o:?}");
}

#[test]
fn coincidental_vocabularies_score_zero() {
    // a stop-set vocabulary, however overlapping, is not an identity
    let sex_a = list(&["m", "f", "x"]);
    let sex_b = list(&["m", "f", "y", "n"]);
    assert_eq!(overlap(&col(&sex_a, 0.2, 3, Some(0.5)), &col(&sex_b, 0.2, 4, Some(0.5))).score, 0.0);
    // alphabetic-only short words are names, not codes
    let colors = list(&["red", "blue", "green"]);
    let statuses = list(&["red", "blue", "amber", "green"]);
    assert_eq!(
        overlap(&col(&colors, 0.1, 3, Some(1.0)), &col(&statuses, 0.1, 4, Some(1.0))).score,
        0.0
    );
    // fewer than three shared values is coincidence
    let two = list(&["301", "302", "303", "304"]);
    let other = list(&["301", "302", "305", "306"]);
    assert_eq!(
        overlap(&col(&two, 0.1, 4, Some(1.0)), &col(&other, 0.1, 4, Some(1.0))).score,
        0.0
    );
    // a null rate past half on either side is not a code list
    let nulls = list(&["401", "402", "403", "404"]);
    let full = list(&["401", "402", "403", "405"]);
    assert_eq!(
        overlap(&col(&nulls, 0.6, 4, Some(1.0)), &col(&full, 0.05, 4, Some(1.0))).score,
        0.0
    );
}
