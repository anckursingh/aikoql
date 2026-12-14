//! Statistics over one column's sampled values. Every number is exact over the sample it was given; raw
//! values (min, max, quantiles, top values) are kept only for a column the owner revealed, and patterns are
//! masked shapes that never hold a character of a source value.

use crate::connector_bridge::{FieldProfile, Unknown, ValueCount};
use std::collections::{BTreeMap, BTreeSet};

/// Most patterns and top values kept per column.
const TOP: usize = 5;
/// Most distinct values a code list keeps (PR 12 R1).
const CODE_LIST_MAX: usize = 200;
/// Longest value a code list keeps, in bytes.
const CODE_LIST_VALUE_BYTES: usize = 64;
/// Most bytes one code list keeps in all.
const CODE_LIST_BYTES: usize = 64 * 1024;
/// Longest pattern kept, in characters.
const PATTERN_CHARS: usize = 32;

/// The masked shape of a value: letters become `A`/`a`, digits `9`, ASCII punctuation and spaces stay,
/// anything else is `?`; runs of one shape character collapse to one; the result is capped. A value of
/// punctuation alone is `?`: its shape would be the value itself.
fn shape(v: &str) -> String {
    let mut out = String::new();
    for ch in v.chars() {
        let m = if ch.is_alphabetic() {
            if ch.is_uppercase() {
                'A'
            } else {
                'a'
            }
        } else if ch.is_numeric() {
            '9'
        } else if ch.is_ascii_punctuation() || ch == ' ' {
            ch
        } else {
            '?'
        };
        if !out.ends_with(m) {
            out.push(m);
            if out.chars().count() == PATTERN_CHARS {
                break;
            }
        }
    }
    if out.is_empty() || out.contains(['A', 'a', '9', '?']) {
        out
    } else {
        "?".into()
    }
}

/// The `TOP` most frequent keys, most frequent first, ties in key order.
fn top(counts: BTreeMap<String, u64>) -> Vec<ValueCount> {
    let mut v: Vec<ValueCount> = counts
        .into_iter()
        .map(|(value, count)| ValueCount { value, count })
        .collect();
    v.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
    v.truncate(TOP);
    v
}

/// The nearest-rank `q` quantile of sorted values.
fn rank<T: Copy>(sorted: &[T], q: f64) -> T {
    let i = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[i - 1]
}

/// Statistics over one column's sampled values (`None` is a null). `reveal` lets raw values into min, max,
/// quantiles and top values; otherwise they are unknown for privacy. The caller sets the method.
pub fn profile_values(values: &[Option<String>], reveal: bool) -> FieldProfile {
    let mut p = FieldProfile {
        samples: values.len() as u64,
        ..Default::default()
    };
    let unknown = |stat: &str, why: Unknown, p: &mut FieldProfile| {
        p.unknown.insert(stat.to_string(), why);
    };
    let raw = if reveal {
        Unknown::Unsupported
    } else {
        Unknown::Privacy
    };
    let present: Vec<&str> = values.iter().flatten().map(String::as_str).collect();
    if values.is_empty() {
        for stat in [
            "presence_ratio",
            "null_ratio",
            "distinct",
            "uniqueness",
            "patterns",
            "outliers",
            "code_list",
        ] {
            unknown(stat, Unknown::Unsupported, &mut p);
        }
        for stat in ["min", "max", "quantiles", "top_k"] {
            unknown(stat, raw, &mut p);
        }
        return p;
    }
    let n = values.len() as f64;
    p.presence_ratio = Some(1.0);
    p.null_ratio = Some((values.len() - present.len()) as f64 / n);
    let distinct: BTreeSet<&str> = present.iter().copied().collect();
    p.distinct = Some(distinct.len() as u64);
    if present.is_empty() {
        for stat in ["uniqueness", "patterns", "outliers", "code_list"] {
            unknown(stat, Unknown::Unsupported, &mut p);
        }
        for stat in ["min", "max", "quantiles", "top_k"] {
            unknown(stat, raw, &mut p);
        }
        return p;
    }
    p.uniqueness = Some(distinct.len() as f64 / present.len() as f64);
    // R1 (PR 12): the code list the cross-source identity measurement compares — a revealed
    // column's distinct values, sorted, when they fit the profile's bounds. Any bound skips the
    // column with a recorded reason; a value is never truncated (truncation would merge distinct
    // codes). The null-rate and stop-set gates live in the measurement's scoring (C2), not here.
    if !reveal {
        unknown("code_list", Unknown::Privacy, &mut p);
    } else if distinct.len() > CODE_LIST_MAX {
        unknown("code_list", Unknown::TooLarge, &mut p);
    } else {
        let bytes: usize = distinct.iter().map(|v| v.len()).sum();
        if distinct.iter().any(|v| v.len() > CODE_LIST_VALUE_BYTES) || bytes > CODE_LIST_BYTES {
            unknown("code_list", Unknown::TooLarge, &mut p);
        } else {
            p.code_list = Some(distinct.iter().map(|v| (*v).to_string()).collect());
        }
    }
    let mut shapes: BTreeMap<String, u64> = BTreeMap::new();
    for v in &present {
        *shapes.entry(shape(v)).or_default() += 1;
    }
    p.patterns = Some(top(shapes));

    // numeric only when every value is a finite number
    let mut numbers: Option<Vec<(f64, &str)>> = present
        .iter()
        .map(|v| {
            v.trim()
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .map(|x| (x, *v))
        })
        .collect();
    if let Some(nums) = numbers.as_mut() {
        nums.sort_by(|a, b| a.0.total_cmp(&b.0));
        let xs: Vec<f64> = nums.iter().map(|(x, _)| *x).collect();
        let (q1, q3) = (rank(&xs, 0.25), rank(&xs, 0.75));
        let fence = 3.0 * (q3 - q1);
        p.outliers = Some(
            xs.iter()
                .filter(|x| **x < q1 - fence || **x > q3 + fence)
                .count() as u64,
        );
    } else {
        unknown("outliers", Unknown::Unsupported, &mut p);
    }

    if !reveal {
        for stat in ["min", "max", "quantiles", "top_k"] {
            unknown(stat, Unknown::Privacy, &mut p);
        }
        return p;
    }
    match &numbers {
        Some(nums) => {
            p.min = Some(nums[0].1.to_string());
            p.max = Some(nums[nums.len() - 1].1.to_string());
            p.quantiles = Some(
                [0.25, 0.5, 0.75]
                    .iter()
                    .map(|q| rank(nums, *q).1.to_string())
                    .collect(),
            );
        }
        None => {
            p.min = distinct.first().map(|v| v.to_string());
            p.max = distinct.last().map(|v| v.to_string());
            unknown("quantiles", Unknown::Unsupported, &mut p);
        }
    }
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for v in &present {
        *counts.entry(v.to_string()).or_default() += 1;
    }
    p.top_k = Some(top(counts));
    p
}
