//! Verification of link candidates against the values a profile already read.
//!
//! A child value is dangling only when a parent read in full lacks it, or when the engine itself,
//! asked through a bounded [`KeyProbe`], says its key lacks it. A parent read in part, a spent
//! budget or an engine that cannot be asked leave a link unverified, never rejected. Values are
//! compared in memory only when both columns are declared the same kind; otherwise the engine
//! compares them. Nothing returned holds a value: only names, counts and ratios.

use crate::link_candidates::{
    affinity, junction_tables, Affinity, MIN_DOMAIN_DISTINCT, TEXT_DOMAIN_RULE,
};
use crate::{
    Cardinality, ConnectorMetadata, LinkCandidate, LinkDetail, LinkStatus, LinkSuggestion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// The share of checked child values a parent may lack before a link is rejected: real data has
/// a few orphans, a wrong link has many.
pub const MAX_DANGLING: f64 = 0.1;

/// The fewest distinct child values a link is verified on: below ten, one miss alone would pass
/// `MAX_DANGLING`, so approximate inclusion needs at least ten distinct values. Fully read
/// distinctive text domains and independently named references can use exact inclusion instead.
pub const MIN_CHECKED: u64 = 10;

/// A complete, exact named domain may be smaller than the approximate-inclusion floor.
const MIN_COMPLETE_NAMED: u64 = 4;

/// A value that stands for "no reference" rather than naming one: empty, blank, `0` or `-1`.
fn placeholder(v: &str) -> bool {
    matches!(v.trim(), "" | "0" | "-1")
}

/// The most an unverified link scores: the name rule's own confidence, since nothing but its name
/// stands behind it. Only values a link was checked against can score it higher.
pub const UNVERIFIED_MAX: f64 = crate::ontology_suggest::NAME_RULE_CONFIDENCE as f64;

/// What a key probe found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probed {
    /// How many of the tuples asked about the parent's key holds.
    Found(u64),
    /// The time budget ran out first.
    Budget,
    /// This engine cannot be asked, or the probe failed.
    Unsupported,
}

/// Asks a parent's key how many of a child's sampled tuples it holds, as the engine compares them.
pub trait KeyProbe {
    /// A complete engine check of a potential single-column key, including nulls.
    /// Connectors that cannot establish this property return None.
    fn unique_key(&mut self, _parent: &str, _column: &str, _ms: u64) -> Option<bool> {
        None
    }
    /// Full distinct child-domain size and number of matches, where supported.
    fn full_relationship(&mut self, _c: &LinkCandidate, _ms: u64) -> Option<(u64, u64)> {
        None
    }
    fn probe(&mut self, parent: &str, key: &[String], tuples: &[Vec<String>], ms: u64) -> Probed;
}

/// The rows a profile read of one container, kept in memory for verification only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeptRows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Every row of the container was read.
    pub complete: bool,
}

pub struct VerifyInput<'a> {
    pub source: &'a str,
    pub meta: &'a ConnectorMetadata,
    pub keys: &'a BTreeMap<String, Vec<String>>,
    pub kept: &'a BTreeMap<String, KeptRows>,
    /// Values were cut to this many characters when read: one that long may be cut, so it is
    /// never compared.
    pub max_chars: usize,
    pub excluded: &'a dyn Fn(&str, &str) -> bool,
    pub observed_at: u64,
    pub deadline: Instant,
    pub max_probes: usize,
    /// The most one probe may take.
    pub ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Verified {
    /// Verified and unverified links, best first.
    pub links: Vec<LinkSuggestion>,
    /// Links the values contradict, with the reason.
    pub rejected: Vec<LinkSuggestion>,
    /// `source.container` of each junction table.
    pub junctions: Vec<String>,
    pub probes: usize,
    pub probes_cut: usize,
}

/// The child's distinct comparable tuples and whether any tuple repeats.
pub(crate) struct ChildValues {
    pub(crate) distinct: BTreeSet<Vec<String>>,
    pub(crate) repeats: bool,
    pub(crate) complete: bool,
    pub(crate) uncut: bool,
}

fn columns_of(kept: &KeptRows, cols: &[String]) -> Option<Vec<usize>> {
    cols.iter()
        .map(|c| kept.columns.iter().position(|k| k == c))
        .collect()
}

pub(crate) fn child_values(
    kept: &KeptRows,
    cols: &[String],
    max_chars: usize,
) -> Option<ChildValues> {
    let at = columns_of(kept, cols)?;
    let mut seen: BTreeSet<Vec<&str>> = BTreeSet::new();
    let mut repeats = false;
    let mut distinct = BTreeSet::new();
    for row in &kept.rows {
        let Some(t) = at
            .iter()
            .map(|&i| row.get(i).and_then(|v| v.as_deref()))
            .collect::<Option<Vec<&str>>>()
        else {
            continue; // a null is no reference
        };
        repeats |= !seen.insert(t.clone());
        if t.iter().all(|v| v.chars().count() < max_chars) {
            distinct.insert(t.iter().map(|v| v.to_string()).collect());
        }
    }
    let uncut = distinct.len() == seen.len();
    Some(ChildValues {
        distinct,
        repeats,
        complete: kept.complete,
        uncut,
    })
}

fn distinctive_domain(values: &ChildValues) -> bool {
    values.complete
        && values.uncut
        && values.distinct.len() as u64 >= MIN_DOMAIN_DISTINCT
        && values
            .distinct
            .iter()
            .all(|tuple| tuple.len() == 1 && tuple[0].chars().any(char::is_alphabetic))
}

fn complete_named_reference(
    c: &LinkCandidate,
    values: &ChildValues,
    parent_complete: bool,
) -> bool {
    if matches!(c.rule, "hierarchy" | "role_title") {
        let direction_matches = (c.rule == "hierarchy") == (c.child == c.parent);
        return direction_matches && values.complete && values.uncut && values.distinct.len() >= 3;
    }
    if parent_complete && c.rule == "partition_subtype" {
        return c.child != c.parent
            && values.complete
            && values.uncut
            && values.distinct.len() >= 2;
    }
    if parent_complete && matches!(c.rule, "class_name" | "role_entity") {
        let minimum = if c.rule == "class_name" { 2 } else { 3 };
        return c.child != c.parent
            && values.complete
            && values.uncut
            && values.distinct.len() >= minimum;
    }
    c.child != c.parent
        && c.child_cols.len() == 1
        && matches!(
            c.rule,
            "class_key"
                | "class_name"
                | "role_key"
                | "recovered_parent"
                | "observed_key"
                | "alternate_unique"
                | "qualified_alias"
                | "role_interfix"
        )
        && values.complete
        && values.uncut
        && values.distinct.len() as u64 >= MIN_COMPLETE_NAMED
}

fn same_kind(input: &VerifyInput, c: &LinkCandidate) -> bool {
    let declared = |container: &str, col: &str| {
        input
            .meta
            .containers
            .iter()
            .find(|x| x.name == container)
            .and_then(|x| x.fields.iter().find(|f| f.name == col))
            .map_or(Affinity::Unknown, |f| affinity(&f.data_type))
    };
    c.child_cols.iter().zip(&c.parent_cols).all(|(a, b)| {
        let (x, y) = (declared(&c.child, a), declared(&c.parent, b));
        x == y && x != Affinity::Unknown
    })
}

/// Exact reverse pairs (A.x -> B.y and B.y -> A.x): the better-named one stands, the other goes.
/// An even pair is kept and both ways are checked: the values may settle which way it runs.
/// Returns the dropped indexes and, for each half of an even pair, its other half.
fn orient(candidates: &[LinkCandidate]) -> (BTreeSet<usize>, BTreeMap<usize, usize>) {
    let end = |t: &str, cols: &[String]| {
        let mut c = cols.to_vec();
        c.sort();
        (t.to_string(), c)
    };
    let mut at: BTreeMap<((String, Vec<String>), (String, Vec<String>)), usize> = BTreeMap::new();
    for (i, c) in candidates.iter().enumerate() {
        at.insert(
            (end(&c.child, &c.child_cols), end(&c.parent, &c.parent_cols)),
            i,
        );
    }
    let (mut dropped, mut even) = (BTreeSet::new(), BTreeMap::new());
    for (i, c) in candidates.iter().enumerate() {
        let back = (end(&c.parent, &c.parent_cols), end(&c.child, &c.child_cols));
        let Some(&j) = at.get(&back) else { continue };
        if j == i {
            continue;
        }
        match c.score.total_cmp(&candidates[j].score) {
            std::cmp::Ordering::Less => {
                dropped.insert(i);
            }
            std::cmp::Ordering::Equal => {
                even.insert(i, j);
            }
            std::cmp::Ordering::Greater => {}
        }
    }
    (dropped, even)
}

/// Checks a complete candidate list, in order, within the deadline and the probe cap.
pub fn verify_links(
    input: &VerifyInput,
    candidates: &[LinkCandidate],
    probe: &mut dyn KeyProbe,
) -> Verified {
    verify_links_with_coverage(input, candidates, probe, true)
}

/// Verify a bounded candidate list. A truncated list cannot establish a unique new small domain.
pub fn verify_links_with_coverage(
    input: &VerifyInput,
    candidates: &[LinkCandidate],
    probe: &mut dyn KeyProbe,
    candidates_complete: bool,
) -> Verified {
    let (dropped, even) = orient(candidates);
    let mut out = Verified::default();
    let mut names: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    // each parent key's values, built once however many candidates point at it
    let mut key_sets: BTreeMap<(String, Vec<String>), BTreeSet<Vec<&str>>> = BTreeMap::new();
    // and each child column's values, read once however many parents it may point at
    let mut child_sets: BTreeMap<(String, Vec<String>), Option<ChildValues>> = BTreeMap::new();
    let mut kept_candidates = Vec::new();
    // (candidate index, status, reason, method, found, checked, cardinality)
    let mut checks = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        if dropped.contains(&i) {
            continue;
        }
        if !c.requires_exact_evidence() {
            kept_candidates.push(c.clone());
        }
        let values = child_sets
            .entry((c.child.clone(), c.child_cols.clone()))
            .or_insert_with(|| {
                input
                    .kept
                    .get(&c.child)
                    .and_then(|k| child_values(k, &c.child_cols, input.max_chars))
            })
            .as_ref();
        let domain = c.rule == TEXT_DOMAIN_RULE;
        if domain && !values.is_some_and(distinctive_domain) {
            continue;
        }
        let cardinality = values.as_ref().and_then(|v| {
            if v.repeats {
                Some(Cardinality::ManyToOne)
            } else {
                v.complete.then_some(Cardinality::OneToOne)
            }
        });
        let full = matches!(c.rule, "observed_full_key" | "short_initial");
        let full_result = if full
            && out.probes < input.max_probes
            && !c.child_cols.iter().any(|k| (input.excluded)(&c.child, k))
            && !c.parent_cols.iter().any(|k| (input.excluded)(&c.parent, k))
            && Instant::now() < input.deadline
        {
            out.probes += 1;
            let left = input.deadline.saturating_duration_since(Instant::now());
            let ms = u64::try_from(left.as_millis())
                .unwrap_or(u64::MAX)
                .min(input.ms);
            probe
                .full_relationship(c, ms)
                .filter(|(checked, found)| found <= checked)
        } else {
            None
        };
        let mut checked = full_result.map_or_else(
            || values.as_ref().map_or(0, |v| v.distinct.len() as u64),
            |(checked, _)| checked,
        );

        // (status, reason, method, found)
        let unverified = |why: &str| (LinkStatus::Unverified, Some(why.to_string()), "none", None);
        let (status, reason, method, found) = if full {
            match full_result {
                Some((checked, found))
                    if (c.rule == "short_initial" && checked >= 50 && found == checked)
                        || (c.rule == "observed_full_key"
                            && checked >= MIN_CHECKED
                            && found >= checked - checked / 1000) =>
                {
                    (LinkStatus::Verified, None, "full_domain", Some(found))
                }
                Some((_, found)) => (
                    LinkStatus::Rejected,
                    Some("dangling_or_few_values".into()),
                    "full_domain",
                    Some(found),
                ),
                None => unverified("full_domain_unavailable"),
            }
        } else if let Some(v) = values.as_ref().filter(|_| {
            checked > 0 && !c.parent_cols.iter().any(|k| (input.excluded)(&c.parent, k))
        }) {
            let d = &v.distinct;
            let parent = input
                .kept
                .get(&c.parent)
                .filter(|p| p.complete && same_kind(input, c))
                .and_then(|p| columns_of(p, &c.parent_cols).map(|at| (p, at)));
            // a parent read in full that holds no row says nothing about what references it
            let empty = input
                .kept
                .get(&c.parent)
                .is_some_and(|p| p.complete && p.rows.is_empty());
            // how many of `d` the parent's key holds: in memory, else by one bounded probe
            let mut measure = |d: &BTreeSet<Vec<String>>| {
                if empty {
                    Err("empty_parent")
                } else if let Some((p, at)) =
                    parent.as_ref().filter(|_| Instant::now() < input.deadline)
                {
                    let keys = key_sets
                        .entry((c.parent.clone(), c.parent_cols.clone()))
                        .or_insert_with(|| {
                            p.rows
                                .iter()
                                .filter_map(|r| {
                                    at.iter()
                                        .map(|&i| r.get(i).and_then(|v| v.as_deref()))
                                        .collect()
                                })
                                .collect()
                        });
                    let hit = d
                        .iter()
                        .filter(|t| {
                            keys.contains(&t.iter().map(String::as_str).collect::<Vec<_>>())
                        })
                        .count();
                    Ok(("in_memory", hit as u64))
                } else {
                    let left = input.deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        Err("budget")
                    } else if out.probes >= input.max_probes {
                        out.probes_cut += 1;
                        Err("probe_cap")
                    } else {
                        out.probes += 1;
                        let ms = u64::try_from(left.as_millis())
                            .unwrap_or(u64::MAX)
                            .min(input.ms);
                        let tuples: Vec<Vec<String>> = d.iter().cloned().collect();
                        match probe.probe(&c.parent, &c.parent_cols, &tuples, ms) {
                            Probed::Found(n) => Ok(("probe", n.min(d.len() as u64))),
                            Probed::Budget => Err("budget"),
                            Probed::Unsupported => Err("unsupported"),
                        }
                    }
                }
            };
            match measure(d) {
                Err(why) => unverified(why),
                Ok((method, hit)) => {
                    let dangling = (checked - hit) as f64 / checked as f64;
                    if dangling > MAX_DANGLING {
                        // still rejected; when the parent holds every value but the placeholders, say so
                        let real: BTreeSet<Vec<String>> = d
                            .iter()
                            .filter(|t| !t.iter().any(|v| placeholder(v)))
                            .cloned()
                            .collect();
                        let only = real.len() < d.len()
                            && (real.is_empty()
                                || measure(&real).is_ok_and(|(_, h)| h == real.len() as u64));
                        let single_zero =
                            only && d.len() == real.len() + 1 && d.contains(&vec!["0".to_string()]);
                        let named_sentinel = single_zero
                            && c.rule == "same_key"
                            && c.score >= 0.9
                            && v.uncut
                            && parent.is_some()
                            && (real.len() as u64 >= MIN_CHECKED
                                || (v.complete && real.len() as u64 >= MIN_COMPLETE_NAMED));
                        // A partial profile may undercount the real domain. If the sample
                        // proved the only missing values are sentinels, the complete engine
                        // count can confirm no additional missing keys exist.
                        let full_sentinel = if single_zero
                            && c.rule == "same_key"
                            && c.score >= 0.9
                            && v.uncut
                            && !v.complete
                            && parent.is_some()
                            && real.len() >= 3
                            && out.probes < input.max_probes
                            && Instant::now() < input.deadline
                        {
                            let sample_missing = checked - hit;
                            let left = input.deadline.saturating_duration_since(Instant::now());
                            let ms = u64::try_from(left.as_millis())
                                .unwrap_or(u64::MAX)
                                .min(input.ms);
                            out.probes += 1;
                            probe.full_relationship(c, ms).filter(|(all, matched)| {
                                *matched >= MIN_CHECKED
                                    && *all >= *matched
                                    && *all - *matched == sample_missing
                            })
                        } else {
                            None
                        };
                        if let Some((all, matched)) = full_sentinel {
                            checked = all;
                            (
                                LinkStatus::Verified,
                                Some("placeholder".into()),
                                "full_domain",
                                Some(matched),
                            )
                        } else if named_sentinel {
                            (
                                LinkStatus::Verified,
                                Some("placeholder".into()),
                                method,
                                Some(hit),
                            )
                        } else {
                            let why = if only { "placeholder" } else { "dangling" };
                            (LinkStatus::Rejected, Some(why.into()), method, Some(hit))
                        }
                    } else if checked < MIN_CHECKED && !(domain && hit == checked) {
                        (
                            LinkStatus::Unverified,
                            Some("few_values".into()),
                            method,
                            Some(hit),
                        )
                    } else {
                        (LinkStatus::Verified, None, method, Some(hit))
                    }
                }
            }
        } else if values.is_none() {
            unverified("not_read")
        } else if checked == 0 {
            unverified("no_values")
        } else {
            unverified("excluded")
        };
        checks.push((i, status, reason, method, found, checked, cardinality));
    }
    let rejected: BTreeSet<usize> = checks
        .iter()
        .filter(|x| x.1 == LinkStatus::Rejected)
        .map(|x| x.0)
        .collect();
    let mut possible: BTreeMap<(&str, &[String]), usize> = BTreeMap::new();
    for (i, status, ..) in &checks {
        let c = &candidates[*i];
        if *status != LinkStatus::Rejected {
            *possible.entry((&c.child, &c.child_cols)).or_default() += 1;
        }
    }
    for (i, mut status, mut reason, method, found, checked, cardinality) in checks {
        let c = &candidates[i];
        // The ten-value floor protects approximate inclusion. A complete named domain can
        // instead be established by exact inclusion, with no competing or reverse candidate.
        if candidates_complete
            && status == LinkStatus::Unverified
            && reason.as_deref() == Some("few_values")
            && found == Some(checked)
            && possible.get(&(c.child.as_str(), c.child_cols.as_slice())) == Some(&1)
            && !c
                .child_cols
                .iter()
                .any(|col| (input.excluded)(&c.child, col))
            && child_sets
                .get(&(c.child.clone(), c.child_cols.clone()))
                .and_then(Option::as_ref)
                .is_some_and(|values| {
                    complete_named_reference(
                        c,
                        values,
                        input.kept.get(&c.parent).is_some_and(|rows| rows.complete),
                    )
                })
        {
            status = LinkStatus::Verified;
            reason = None;
        }
        // both ways hold: nothing says which way the reference runs
        if status == LinkStatus::Verified && even.get(&i).is_some_and(|j| !rejected.contains(j)) {
            status = LinkStatus::Unverified;
            reason = Some("direction".into());
        }
        if c.requires_exact_evidence() && !(c.rule == "values" && status == LinkStatus::Rejected) {
            // A weak name never creates a link without exact inclusion and a single possible parent.
            if status != LinkStatus::Verified
                || (!matches!(c.rule, "observed_full_key" | "qualified_suffix")
                    && found != Some(checked))
                || possible.get(&(c.child.as_str(), c.child_cols.as_slice())) != Some(&1)
                || c.child_cols
                    .iter()
                    .any(|col| (input.excluded)(&c.child, col))
            {
                continue;
            }
            kept_candidates.push(c.clone());
        }
        let mut signals = vec![(c.rule.to_string(), c.score)];
        if let Some(hit) = found {
            signals.push(("inclusion".into(), hit as f64 / checked as f64));
        }
        let mut score = signals.iter().map(|(_, s)| s).sum::<f64>() / signals.len() as f64;
        if status == LinkStatus::Unverified {
            score = score.min(UNVERIFIED_MAX);
        }
        let at = |t: &str, col: &str| format!("{}.{t}.{col}", input.source);
        let used = names.entry(c.child.as_str()).or_default();
        let mut name = format!("for_{}", c.predicate);
        if !used.insert(name.clone()) {
            name = format!("for_{}_{}", c.predicate, c.child_cols.join("_"));
            used.insert(name.clone());
        }
        let link = LinkSuggestion {
            name,
            unchecked: None,
            from: at(&c.child, &c.child_cols[0]),
            to: at(&c.parent, &c.parent_cols[0]),
            confidence: score as f32,
            evidence: vec![format!(
                "{} ({}) of {} {} the key of {} ({})",
                c.child_cols.join(", "),
                c.rule,
                c.child,
                if c.rule == TEXT_DOMAIN_RULE {
                    "relates to"
                } else {
                    "names"
                },
                c.parent,
                c.parent_cols.join(", ")
            )],
            detail: Some(LinkDetail {
                predicate: c.predicate.clone(),
                join_from: c.child_cols.iter().map(|col| at(&c.child, col)).collect(),
                join_to: c.parent_cols.iter().map(|col| at(&c.parent, col)).collect(),
                cardinality,
                signals,
                score,
                status,
                reason,
                method: method.into(),
                checked,
                found,
                observed_at: input.observed_at,
            }),
        };
        if status == LinkStatus::Rejected {
            out.rejected.push(link);
        } else {
            out.links.push(link);
        }
    }
    out.junctions = junction_tables(input.keys, &kept_candidates)
        .into_iter()
        .map(|t| format!("{}.{t}", input.source))
        .collect();
    out
}
