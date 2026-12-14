//! PR 12 C2 (AIKOQL-007): the cross-source identity measurement — how alike two columns' code
//! lists are, with the gates that keep coincidental vocabularies out. The score is a score with
//! its policy version, never a confidence.

use std::collections::BTreeSet;

/// The measurement policy this score was computed under.
pub const POLICY_VERSION: u32 = 1;
/// A pair scoring below this is not even proposed (noise control).
pub const SCORE_MIN: f64 = 0.1;

/// One column's measured facts, as the profile stores them.
#[derive(Clone, Debug)]
pub struct ColumnSummary<'a> {
    pub code_list: &'a [String],
    pub null_ratio: f64,
    pub distinct: u64,
    pub uniqueness: Option<f64>,
}

/// What the measurement found for one pair.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overlap {
    pub shared: usize,
    pub jaccard: f64,
    pub score: f64,
}

/// A literal boolean/sex vocabulary: however overlapping, it is not an identity.
fn stop_set(v: &str) -> bool {
    matches!(
        v.to_ascii_lowercase().as_str(),
        "0" | "1"
            | "t"
            | "f"
            | "y"
            | "n"
            | "yes"
            | "no"
            | "true"
            | "false"
            | "m"
            | "f"
            | "male"
            | "female"
    )
}

/// A stop-set value or any single character: a 0/1/2 vocabulary is coincidence, not a code list.
fn stop_like(v: &str) -> bool {
    v.chars().count() == 1 || stop_set(v)
}

/// Whether the shared values are code-like: a digit-bearing value, or a mean length of eight or
/// more. Alphabetic-only short values are names, not codes.
fn code_like(shared: &[&str]) -> bool {
    let mean = shared.iter().map(|v| v.len()).sum::<usize>() as f64 / shared.len().max(1) as f64;
    shared.iter().any(|v| v.chars().any(|c| c.is_numeric())) || mean >= 8.0
}

/// Shannon character entropy over the shared values' bytes, the informativeness's first factor.
fn char_entropy(shared: &[&str]) -> f64 {
    let mut counts = [0usize; 256];
    let mut total = 0usize;
    for v in shared {
        for &b in v.as_bytes() {
            counts[b as usize] += 1;
            total += 1;
        }
    }
    if total == 0 {
        return 0.0;
    }
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / total as f64;
            -p * p.log2()
        })
        .sum()
}

/// Jaccard × informativeness, zeroed by the coincidence gates: shared < 3, either side's
/// distinct < 3, a stop-set vocabulary, values that are not code-like, or a null rate past half
/// on either side. Partial overlap expresses uncertainty through the lower Jaccard, never
/// inflated.
pub fn overlap(a: &ColumnSummary, b: &ColumnSummary) -> Overlap {
    let set_a: BTreeSet<&str> = a.code_list.iter().map(String::as_str).collect();
    let set_b: BTreeSet<&str> = b.code_list.iter().map(String::as_str).collect();
    let shared: Vec<&str> = set_b
        .iter()
        .filter(|v| set_a.contains(**v))
        .copied()
        .collect();
    let union = set_a
        .len()
        .saturating_add(set_b.len())
        .saturating_sub(shared.len());
    let jaccard = if union == 0 {
        0.0
    } else {
        shared.len() as f64 / union as f64
    };
    let finite = a.null_ratio.is_finite()
        && b.null_ratio.is_finite()
        && a.uniqueness.is_none_or(|u| u.is_finite() && u >= 0.0)
        && b.uniqueness.is_none_or(|u| u.is_finite() && u >= 0.0);
    let mut score = 0.0;
    let ok = finite
        && shared.len() >= 3
        && a.distinct >= 3
        && b.distinct >= 3
        && (0.0..=0.5).contains(&a.null_ratio)
        && (0.0..=0.5).contains(&b.null_ratio)
        && !shared.iter().all(|v| stop_like(v))
        && code_like(&shared);
    if ok {
        // a duplicate-laden column is less informative (uniqueness = distinct / present)
        let dup_factor = a
            .uniqueness
            .zip(b.uniqueness)
            .map(|(x, y)| x.min(y))
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        // entropy normalized by its own maximum, so the product stays in [0, 1]; the length's
        // role is the code-like gate, not a factor (a short digit code is a code)
        let entropy = char_entropy(&shared);
        let total_bytes = shared.iter().map(|v| v.len()).sum::<usize>();
        let entropy_norm = (entropy / (total_bytes as f64).log2().max(1.0)).clamp(0.0, 1.0);
        score = (jaccard * entropy_norm * dup_factor).clamp(0.0, 1.0);
    }
    Overlap {
        shared: shared.len(),
        jaccard,
        score,
    }
}
