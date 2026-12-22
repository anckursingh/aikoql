//! Link candidates within one source, before any value is checked.
//!
//! A candidate ties a child's columns to a parent's unique key. It is admitted by a name that
//! ties the child to that parent (its class, its key, or both), or, for a text identifier only,
//! by the two columns' profiles. Integer columns are never admitted by values alone: small
//! integers overlap any parent's key range, so only a name can say which parent they mean.
//! Verification, not this module, decides whether a candidate holds.

use crate::ontology_draft::canonical_property;
use crate::ontology_suggest::{class_tokens, tokens, GENERIC};
use crate::{ConnectorMetadata, ContainerInfo, FieldInfo, SemanticType};
use std::collections::{BTreeMap, BTreeSet};

/// A child's columns that may reference a parent's unique key.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkCandidate {
    pub child: String,
    /// In the order of `parent_cols`.
    pub child_cols: Vec<String>,
    pub parent: String,
    pub parent_cols: Vec<String>,
    /// What the reference means, from the child's column name.
    pub predicate: String,
    /// Which rule admitted it: `class_key`, `same_key`, `role_key`, `class_name`, `composite_names`
    /// or `values`.
    pub rule: &'static str,
    /// The name signal's score (`values`: the profile signal's).
    pub score: f64,
}

/// Distinct values a child column needs before its profile alone can make it a candidate.
pub const MIN_DISTINCT: u64 = 3;

/// The most candidates one source gives; the rest are counted, best first kept.
pub const MAX_CANDIDATES: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Affinity {
    Int,
    Num,
    Text,
    Bytes,
    Unknown,
}

pub(crate) fn affinity(declared: &str) -> Affinity {
    let t = declared.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| t.contains(k));
    if t.is_empty() {
        Affinity::Unknown
    } else if t.contains("int") {
        Affinity::Int
    } else if has(&["char", "text", "clob", "string", "uuid"]) {
        Affinity::Text
    } else if has(&["real", "floa", "doub", "dec", "numeric", "number"]) {
        Affinity::Num
    } else if has(&["blob", "bytea", "binary"]) {
        Affinity::Bytes
    } else {
        Affinity::Unknown
    }
}

/// Whether the engine could compare the two columns' values as equal.
pub(crate) fn comparable(a: &FieldInfo, b: &FieldInfo) -> bool {
    comparable_types(&a.data_type, &b.data_type)
}

pub(crate) fn comparable_types(a: &str, b: &str) -> bool {
    use Affinity::*;
    match (affinity(a), affinity(b)) {
        (Bytes, _) | (_, Bytes) => false,
        (Unknown, _) | (_, Unknown) => true,
        (Int, Num) | (Num, Int) => true,
        (x, y) => x == y,
    }
}

fn name_tokens(name: &str) -> Vec<String> {
    tokens(&canonical_property(name))
}

fn generic(key: &[String]) -> bool {
    key.iter().all(|t| GENERIC.contains(&t.as_str()))
}

/// The child's tokens without a trailing number (`club_id_2` reads as `club_id`).
fn stem(mut t: Vec<String>) -> Vec<String> {
    if t.len() > 1
        && t.last()
            .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
    {
        t.pop();
    }
    t
}

fn ends_with(t: &[String], tail: &[String]) -> bool {
    t.len() > tail.len() && t.ends_with(tail)
}

/// The single-column name rules, best first: (rule, score, predicate).
fn name_match(
    child: &[String],
    class: &[String],
    table: &[String],
    key: &[String],
) -> Option<(&'static str, f64, String)> {
    let class_name = class.join("_");
    let c = stem(child.to_vec());
    // <class>_<key> or <table>_<key> (customer_id -> customers.id), also unseparated (customerid)
    for whole in [[class, key].concat(), [table, key].concat()] {
        if c == whole || (c.len() == 1 && c[0] == whole.concat()) {
            return Some(("class_key", 0.9, class_name));
        }
    }
    if !generic(key) {
        // the key's own name: best for the parent the key belongs to
        if c == key {
            let own = key.starts_with(class) || key.starts_with(table);
            return Some(("same_key", if own { 0.9 } else { 0.8 }, class_name));
        }
        // a role before the key: recorded_by_staff_id -> staff.staff_id
        if ends_with(&c, key) {
            return Some(("role_key", 0.8, c[..c.len() - key.len()].join("_")));
        }
    } else {
        // a role before <class>_<key>: manager_employee_id -> employee.id
        let whole = [class, key].concat();
        if ends_with(&c, &whole) {
            return Some(("role_key", 0.8, c[..c.len() - whole.len()].join("_")));
        }
    }
    // the column is named for the class: team -> team.team_id
    if c == class || c == table {
        return Some(("class_name", 0.6, class_name));
    }
    None
}

fn semantic(f: &FieldInfo) -> Vec<SemanticType> {
    f.profile
        .as_ref()
        .and_then(|p| p.semantic_types.as_ref())
        .map(|ts| ts.iter().map(|t| t.semantic_type.clone()).collect())
        .unwrap_or_default()
}

/// A text identifier pair the profiles alone admit: both sides an identifier of one kind, the
/// child no enumeration, flag or unit, and enough distinct values to mean anything.
fn value_match(child: &FieldInfo, parent: &FieldInfo) -> bool {
    let text = |f: &FieldInfo| affinity(&f.data_type) == Affinity::Text;
    if !text(child) || !text(parent) {
        return false;
    }
    let (c, p) = (semantic(child), semantic(parent));
    let against = [
        SemanticType::Enumeration,
        SemanticType::Boolean,
        SemanticType::Unit,
    ];
    if c.iter().any(|t| against.contains(t)) {
        return false;
    }
    let ids = [SemanticType::Identifier, SemanticType::Uuid];
    let shared = ids.iter().any(|t| c.contains(t) && p.contains(t));
    let distinct = child.profile.as_ref().and_then(|p| p.distinct).unwrap_or(0);
    shared && distinct >= MIN_DISTINCT
}

fn field<'a>(c: &'a ContainerInfo, name: &str) -> Option<&'a FieldInfo> {
    c.fields.iter().find(|f| f.name == name)
}

/// Every candidate of one source, best first, at most `max`; and how many more were cut.
/// `keys` maps each container to the unique key the source declares (see `declared_identity`);
/// a container without one is never a parent.
pub fn link_candidates(
    meta: &ConnectorMetadata,
    keys: &BTreeMap<String, Vec<String>>,
    max: usize,
) -> (Vec<LinkCandidate>, usize) {
    let by_name: BTreeMap<&str, &ContainerInfo> = meta
        .containers
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let mut out: Vec<LinkCandidate> = Vec::new();
    for (child_name, child) in &by_name {
        // per child column, the parents its best rule names (ties kept: verification decides)
        let mut best: BTreeMap<&str, Vec<LinkCandidate>> = BTreeMap::new();
        for (parent_name, key) in keys {
            let Some(parent) = by_name.get(parent_name.as_str()) else {
                continue;
            };
            let Some(key_fields) = key
                .iter()
                .map(|k| field(parent, k))
                .collect::<Option<Vec<&FieldInfo>>>()
            else {
                continue;
            };
            if let [kf] = key_fields[..] {
                let class = class_tokens(parent_name);
                let table = name_tokens(parent_name);
                let kt = name_tokens(&kf.name);
                for f in &child.fields {
                    // a key never references itself
                    if *child_name == parent_name.as_str() && f.name == kf.name {
                        continue;
                    }
                    if !comparable(f, kf) {
                        continue;
                    }
                    let found = name_match(&name_tokens(&f.name), &class, &table, &kt)
                        .or_else(|| value_match(f, kf).then(|| ("values", 0.5, String::new())));
                    let Some((rule, score, predicate)) = found else {
                        continue;
                    };
                    let here = best.entry(f.name.as_str()).or_default();
                    let top = here.first().map_or(f64::MIN, |c| c.score);
                    if score > top {
                        here.clear();
                    }
                    if score >= top {
                        here.push(LinkCandidate {
                            child: child_name.to_string(),
                            child_cols: vec![f.name.clone()],
                            parent: parent_name.clone(),
                            parent_cols: key.clone(),
                            predicate: if predicate.is_empty() {
                                class.join("_")
                            } else {
                                predicate
                            },
                            rule,
                            score,
                        });
                    }
                }
            } else if *child_name != parent_name.as_str() {
                // a composite key the child names column for column
                let cols: Option<Vec<&FieldInfo>> = key
                    .iter()
                    .map(|k| child.fields.iter().find(|f| f.name.eq_ignore_ascii_case(k)))
                    .collect();
                let Some(cols) = cols else {
                    continue;
                };
                if cols.iter().zip(&key_fields).all(|(c, k)| comparable(c, k)) {
                    out.push(LinkCandidate {
                        child: child_name.to_string(),
                        child_cols: cols.iter().map(|f| f.name.clone()).collect(),
                        parent: parent_name.clone(),
                        parent_cols: key.clone(),
                        predicate: class_tokens(parent_name).join("_"),
                        rule: "composite_names",
                        score: 0.9,
                    });
                }
            }
        }
        out.extend(best.into_values().flatten());
    }
    out.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| {
            (&a.child, &a.child_cols, &a.parent).cmp(&(&b.child, &b.child_cols, &b.parent))
        })
    });
    let cut = out.len().saturating_sub(max);
    out.truncate(max);
    (out, cut)
}

/// Containers whose key is exactly two or more of their own candidates' column groups.
pub fn junction_tables(
    keys: &BTreeMap<String, Vec<String>>,
    candidates: &[LinkCandidate],
) -> Vec<String> {
    let mut out = Vec::new();
    for (container, key) in keys {
        if key.len() < 2 {
            continue;
        }
        let key: BTreeSet<&str> = key.iter().map(String::as_str).collect();
        let groups: BTreeSet<BTreeSet<&str>> = candidates
            .iter()
            .filter(|c| &c.child == container)
            .map(|c| {
                c.child_cols
                    .iter()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>()
            })
            .filter(|g| g.is_subset(&key))
            .collect();
        let covered: BTreeSet<&str> = groups.iter().flatten().copied().collect();
        if groups.len() >= 2 && covered == key {
            out.push(container.clone());
        }
    }
    out
}
