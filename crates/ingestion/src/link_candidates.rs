//! Link candidates within one source, before any value is checked.
//!
//! A candidate ties a child's columns to a parent's unique key. It is admitted by a name that
//! ties the child to that parent (its class, its key, or both), or by a text column's profile.
//! Integer columns are never admitted by values alone: small
//! integers overlap any parent's key range, so only a name can say which parent they mean.
//! Verification, not this module, decides whether a candidate holds.

use crate::ontology_draft::canonical_property;
use crate::ontology_suggest::{class_tokens, fold_entity_synonyms, tokens, GENERIC};
use crate::{ConnectorMetadata, ContainerInfo, FieldInfo, SemanticType};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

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

impl LinkCandidate {
    /// Weak names and value-only candidates need exact, unambiguous verification before use.
    pub fn requires_exact_evidence(&self) -> bool {
        matches!(
            self.rule,
            ABBREVIATED_KEY_RULE
                | TEXT_DOMAIN_RULE
                | "values"
                | "recovered_parent"
                | "observed_key"
                | "observed_full_key"
                | "role_companion"
                | "hierarchy"
                | "role_title"
                | "qualified_suffix"
                | "role_interfix"
                | "short_initial"
                | "partition_subtype"
                | "role_entity"
                | "alternate_unique"
                | "qualified_composite"
                | "qualified_alias"
        )
    }
}

/// Distinct values a child column needs before its profile alone can make it a candidate.
pub const MIN_DISTINCT: u64 = 3;

/// The most candidates one source gives; the rest are counted, best first kept.
pub const MAX_CANDIDATES: usize = 2000;

/// A weak name match that must be corroborated by exact value inclusion.
pub(crate) const ABBREVIATED_KEY_RULE: &str = "abbreviated_key";
pub(crate) const TEXT_DOMAIN_RULE: &str = "text_domain";
pub(crate) const MIN_DOMAIN_DISTINCT: u64 = 4;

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

pub(crate) fn name_tokens(name: &str) -> Vec<String> {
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
pub(crate) fn name_match(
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
            let own = owns_key(key, class) || owns_key(key, table);
            return Some(("same_key", if own { 0.9 } else { 0.8 }, class_name));
        }
        // A connector may spell the same entity-owned key with different separators.
        if c.concat() == key.concat() && (owns_key(key, class) || owns_key(key, table)) {
            return Some(("qualified_alias", 0.8, class_name));
        }
        let normalized_key = fold_entity_synonyms(key);
        if normalized_key.last().is_some_and(|t| t == "id")
            && fold_entity_synonyms(&c) == normalized_key
            && c != key
            && owns_key(&normalized_key, class)
        {
            return Some(("qualified_alias", 0.4, class_name));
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
    // A multi-word role may sit between an explicitly owned entity and its key.
    if c.starts_with(class)
        && c.len() > class.len() + 2
        && c.last().is_some_and(|t| t == "id")
        && key.last().is_some_and(|t| t == "id")
        && !generic(key)
        && owns_key(key, class)
    {
        return Some(("role_interfix", 0.45, class_name));
    }
    // A qualified entity name may drop the domain qualifier in a reference.
    if class.len() > 1
        && c.len() == 1
        && c[0].len() >= 4
        && class.last() == c.first()
        && generic(key)
    {
        return Some(("qualified_suffix", 0.45, class_name));
    }
    // the column is named for the class: team -> team.team_id
    if c == class || c == table {
        return Some(("class_name", 0.6, class_name));
    }
    None
}

/// A compact identifier may use a shortened entity stem (e.g. acctid).
fn owns_key(key: &[String], entity: &[String]) -> bool {
    if key.starts_with(entity) {
        return true;
    }
    let (Some(key), [entity]) = (key.concat().strip_suffix("id").map(str::to_owned), entity) else {
        return false;
    };
    key.len() >= 3 && entity.starts_with(&key)
}

/// The entity name and key suffix both have to be present in an abbreviated reference.
/// A role may replace the explicit key suffix only when the parent key names its entity.
fn qualified_alias(child: &[String], class: &[String], key: &[String]) -> bool {
    let entity = class.concat();
    let child = child.concat();
    let key = key.concat();
    if entity.len() < 4 || !key.starts_with(&entity) {
        return false;
    }
    let role = child.strip_suffix(&entity).is_some_and(|r| r.len() >= 3);
    let shortened = child.strip_suffix("id").is_some_and(|prefix| {
        prefix.len() >= 4
            && entity.starts_with(prefix)
            && prefix.len() < entity.len()
            && key.ends_with("id")
    });
    (role && ["id", "code", "number"].contains(&&key[entity.len()..])) || shortened
}

/// A shortened entity name with a complete key suffix (cust_id -> customer.id).
/// Require a real prefix of at least three characters and an explicit key token.
fn abbreviated_key(child: &[String], target: &[String]) -> bool {
    child.len() == target.len()
        && target.last().is_some_and(|t| GENERIC.contains(&t.as_str()))
        && child.iter().zip(target).all(|(c, t)| {
            c == t || (!GENERIC.contains(&t.as_str()) && c.len() >= 3 && t.starts_with(c))
        })
        && child != target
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

fn text_domain_match(child: &FieldInfo, parent: &FieldInfo) -> bool {
    if child.is_primary_key
        || affinity(&child.data_type) != Affinity::Text
        || affinity(&parent.data_type) != Affinity::Text
        || child.profile.as_ref().and_then(|p| p.distinct).unwrap_or(0) < MIN_DOMAIN_DISTINCT
    {
        return false;
    }
    let types = semantic(child);
    !types.contains(&SemanticType::Boolean)
        && !types.contains(&SemanticType::Unit)
        && !(types.contains(&SemanticType::Enumeration)
            && (types.contains(&SemanticType::Identifier) || types.contains(&SemanticType::Uuid)))
}

fn field<'a>(c: &'a ContainerInfo, name: &str) -> Option<&'a FieldInfo> {
    c.fields.iter().find(|f| f.name == name)
}

fn candidate_order(a: &LinkCandidate, b: &LinkCandidate) -> Ordering {
    b.score.total_cmp(&a.score).then_with(|| {
        (&a.child, &a.child_cols, &a.parent).cmp(&(&b.child, &b.child_cols, &b.parent))
    })
}

struct Ranked(LinkCandidate);

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        candidate_order(&self.0, &other.0)
    }
}

fn retain_candidate(out: &mut BinaryHeap<Ranked>, candidate: LinkCandidate, max: usize) {
    if out.len() < max {
        out.push(Ranked(candidate));
    } else if out
        .peek()
        .is_some_and(|worst| candidate_order(&candidate, &worst.0).is_lt())
    {
        out.pop();
        out.push(Ranked(candidate));
    }
}

#[derive(Default)]
struct BestCandidates {
    score: Option<f64>,
    kept: Vec<LinkCandidate>,
    count: usize,
}

struct ParentTarget<'a> {
    name: &'a str,
    key: &'a Vec<String>,
    fields: Vec<&'a FieldInfo>,
    class: Vec<String>,
    table: Vec<String>,
    key_tokens: Vec<String>,
    class_key: Vec<String>,
    table_key: Vec<String>,
}

impl ParentTarget<'_> {
    fn named_match(
        &self,
        child: &str,
        f: &FieldInfo,
        child_tokens: &[String],
    ) -> Option<(&'static str, f64, String)> {
        let [kf] = self.fields.as_slice() else {
            return None;
        };
        if child == self.name && f.name == kf.name {
            return None;
        }
        let alias = child != self.name
            && !f.is_primary_key
            && qualified_alias(child_tokens, &self.class, &self.key_tokens);
        if !comparable(f, kf) {
            let numeric_text = matches!(
                (affinity(&f.data_type), affinity(&kf.data_type)),
                (Affinity::Int, Affinity::Text) | (Affinity::Text, Affinity::Int)
            );
            return (alias && numeric_text).then(|| ("qualified_alias", 0.4, String::new()));
        }
        let role_entity = child != self.name
            && !f.is_primary_key
            && self.class.len() == 1
            && self.class[0].len() >= 4
            && child_tokens
                .concat()
                .strip_suffix(&self.class[0])
                .is_some_and(|prefix| prefix.len() >= 3);
        name_match(child_tokens, &self.class, &self.table, &self.key_tokens)
            .filter(|(rule, _, _)| *rule != "role_interfix" || !f.is_primary_key)
            .or_else(|| alias.then(|| ("qualified_alias", 0.4, String::new())))
            .or_else(|| role_entity.then(|| ("role_entity", 0.35, String::new())))
            .or_else(|| value_match(f, kf).then(|| ("values", 0.5, String::new())))
            .or_else(|| {
                [
                    self.class_key.as_slice(),
                    self.table_key.as_slice(),
                    self.key_tokens.as_slice(),
                ]
                .iter()
                .any(|target| abbreviated_key(child_tokens, target))
                .then(|| (ABBREVIATED_KEY_RULE, 0.4, String::new()))
            })
            .or_else(|| {
                (child != self.name && text_domain_match(f, kf))
                    .then(|| (TEXT_DOMAIN_RULE, 0.3, String::new()))
            })
    }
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
    let mut out: BinaryHeap<Ranked> = BinaryHeap::new();
    let mut total = 0usize;
    let parents: Vec<_> = keys
        .iter()
        .filter_map(|(name, key)| {
            if key.is_empty() {
                return None;
            }
            let parent = by_name.get(name.as_str())?;
            let fields = key
                .iter()
                .map(|k| field(parent, k))
                .collect::<Option<Vec<_>>>()?;
            let class = class_tokens(name);
            let table = name_tokens(name);
            let key_tokens = fields
                .first()
                .map_or_else(Vec::new, |f| name_tokens(&f.name));
            let class_key = [class.as_slice(), key_tokens.as_slice()].concat();
            let table_key = [table.as_slice(), key_tokens.as_slice()].concat();
            Some(ParentTarget {
                name,
                key,
                fields,
                class,
                table,
                key_tokens,
                class_key,
                table_key,
            })
        })
        .collect();
    for (child_name, child) in &by_name {
        // Only one column's tied best candidates and the global top-k queue are held at once.
        for f in &child.fields {
            let child_tokens = name_tokens(&f.name);
            let mut here = BestCandidates::default();
            for parent in &parents {
                let Some((rule, score, predicate)) =
                    parent.named_match(child_name, f, &child_tokens)
                else {
                    continue;
                };
                let top = here.score.unwrap_or(f64::MIN);
                if score > top {
                    here.kept.clear();
                    here.count = 0;
                    here.score = Some(score);
                }
                if score >= top {
                    here.count += 1;
                    if here.kept.len() == max {
                        continue;
                    }
                    here.kept.push(LinkCandidate {
                        child: child_name.to_string(),
                        child_cols: vec![f.name.clone()],
                        parent: parent.name.to_string(),
                        parent_cols: parent.key.clone(),
                        predicate: if predicate.is_empty() {
                            parent.class.join("_")
                        } else {
                            predicate
                        },
                        rule,
                        score,
                    });
                }
            }
            total += here.count;
            for candidate in here.kept {
                retain_candidate(&mut out, candidate, max);
            }
        }
        for parent in &parents {
            if parent.fields.len() != 1 && *child_name != parent.name {
                // a composite key the child names column for column
                let cols: Option<Vec<&FieldInfo>> = parent
                    .key
                    .iter()
                    .map(|k| child.fields.iter().find(|f| f.name.eq_ignore_ascii_case(k)))
                    .collect();
                let Some(cols) = cols else {
                    continue;
                };
                if cols
                    .iter()
                    .zip(&parent.fields)
                    .all(|(c, k)| comparable(c, k))
                {
                    total += 1;
                    retain_candidate(
                        &mut out,
                        LinkCandidate {
                            child: child_name.to_string(),
                            child_cols: cols.iter().map(|f| f.name.clone()).collect(),
                            parent: parent.name.to_string(),
                            parent_cols: parent.key.clone(),
                            predicate: parent.class.join("_"),
                            rule: "composite_names",
                            score: 0.9,
                        },
                        max,
                    );
                }
            }
        }
    }
    let cut = total.saturating_sub(out.len());
    let out = out
        .into_sorted_vec()
        .into_iter()
        .map(|ranked| ranked.0)
        .collect();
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
