//! Proposals, never decisions: which containers of different sources look like
//! the same concept, and which of their fields look like the same property.
//!
//! Deterministic evidence only (names, a small synonym table, key roles,
//! value types). A suggestion carries its confidence and the evidence behind
//! it; a human applies it as an explicit [`crate::ClassMerge`] or ignores it.

use crate::connector_bridge::{class_name_for_container, ContainerInfo, FieldInfo};
use crate::ontology_draft::{
    canonical_property, declared_identity_why, field_value_type, SourceInput,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Two fields that look like one property.
#[derive(Clone, Debug, PartialEq)]
pub struct PropertyMatch {
    pub a_field: String,
    pub b_field: String,
    pub confidence: f32,
    pub evidence: Vec<String>,
}

/// Two `"<source>.<container>"` references that look like one concept.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeSuggestion {
    pub a: String,
    pub b: String,
    pub confidence: f32,
    pub evidence: Vec<String>,
    /// Only pairs whose canonical names differ: the ones an alignment would change.
    pub properties: Vec<PropertyMatch>,
}

/// Words that mean the same entity in common schemas. Deliberately short: a
/// wrong synonym is a false suggestion, a missing one only a missed hint.
const SYNONYMS: [(&str, &str); 4] = [
    ("customer", "client"),
    ("employee", "staff"),
    ("vendor", "supplier"),
    ("person", "individual"),
];

/// Tokens that say a field is a key or reference, not what it identifies.
pub(crate) const GENERIC: [&str; 8] = ["id", "key", "no", "num", "number", "ref", "fk", "pk"];

/// A field name shared by this many containers is too common to be evidence.
const TOO_COMMON: usize = 200;
const MAX_SUGGESTIONS: usize = 200;
const THRESHOLD: f32 = 0.5;

struct Item<'a> {
    key: String,
    source: &'a str,
    container: &'a ContainerInfo,
    class_tokens: Vec<String>,
}

pub(crate) fn tokens(canonical: &str) -> Vec<String> {
    canonical
        .split(['_', '.'])
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Class tokens with synonyms folded onto their first spelling.
pub(crate) fn class_tokens(container: &str) -> Vec<String> {
    tokens(&canonical_property(&class_name_for_container(container)))
        .into_iter()
        .map(|t| {
            SYNONYMS
                .iter()
                .find(|(_, alt)| *alt == t)
                .map_or(t.clone(), |(main, _)| main.to_string())
        })
        .collect()
}

fn value_type_factor(a: &FieldInfo, b: &FieldInfo) -> (f32, Option<String>) {
    let (ta, tb) = (field_value_type(a).0, field_value_type(b).0);
    if ta == tb {
        (1.0, None)
    } else if matches!((ta, tb), ("Int", "Float") | ("Float", "Int")) {
        (0.9, None)
    } else {
        (0.5, Some(format!("value types differ ({ta} vs {tb})")))
    }
}

/// How alike two fields are, with the reason; `None` when not at all.
fn field_match(a: &FieldInfo, b: &FieldInfo) -> Option<(f32, Vec<String>)> {
    let (ca, cb) = (canonical_property(&a.name), canonical_property(&b.name));
    let (base, why) = if a.is_primary_key && b.is_primary_key {
        (1.0, "both are the primary key".to_string())
    } else if ca == cb {
        (1.0, format!("same name {ca}"))
    } else {
        let (ta, tb) = (tokens(&ca), tokens(&cb));
        let (small, large) = if ta.len() <= tb.len() {
            (&ta, &tb)
        } else {
            (&tb, &ta)
        };
        let contained = !small.is_empty()
            && small.iter().all(|t| large.contains(t))
            && small.iter().any(|t| !GENERIC.contains(&t.as_str()));
        if !contained
            || a.is_primary_key != b.is_primary_key && (a.is_primary_key || b.is_primary_key)
        {
            return None;
        }
        (
            0.8,
            format!("{} is contained in {}", small.join("_"), large.join("_")),
        )
    };
    let (factor, note) = value_type_factor(a, b);
    let mut evidence = vec![why];
    evidence.extend(note);
    Some((base * factor, evidence))
}

/// Greedy one-to-one field matching, best pairs first; the order of ties is
/// the order of the fields, so the result is deterministic.
fn match_fields(
    a: &ContainerInfo,
    b: &ContainerInfo,
) -> Vec<(usize, usize, f32, Vec<String>, bool)> {
    let mut cands = Vec::new();
    for (i, fa) in a.fields.iter().enumerate() {
        for (j, fb) in b.fields.iter().enumerate() {
            if let Some((score, ev)) = field_match(fa, fb) {
                if score >= THRESHOLD {
                    cands.push((i, j, score, ev, fa.is_primary_key && fb.is_primary_key));
                }
            }
        }
    }
    cands.sort_by(|x, y| y.2.total_cmp(&x.2).then(x.0.cmp(&y.0)).then(x.1.cmp(&y.1)));
    let (mut used_a, mut used_b) = (vec![false; a.fields.len()], vec![false; b.fields.len()]);
    cands
        .into_iter()
        .filter(|(i, j, ..)| {
            let free = !used_a[*i] && !used_b[*j];
            used_a[*i] |= free;
            used_b[*j] |= free;
            free
        })
        .collect()
}

fn score_pair(a: &Item, b: &Item) -> Option<MergeSuggestion> {
    let mut evidence = Vec::new();
    let name = if a.class_tokens == b.class_tokens {
        let same = class_name_for_container(&a.container.name)
            == class_name_for_container(&b.container.name);
        evidence.push(if same {
            format!(
                "class names match: {}",
                class_name_for_container(&a.container.name)
            )
        } else {
            format!(
                "synonym names: {} ~ {}",
                a.container.name.to_lowercase(),
                b.container.name.to_lowercase()
            )
        });
        if same {
            1.0
        } else {
            0.8
        }
    } else {
        0.0
    };
    let pairs = match_fields(a.container, b.container);
    // a shared key alone proves nothing: every table has one
    let informative: Vec<_> = pairs.iter().filter(|p| !p.4).collect();
    let denom = a
        .container
        .fields
        .len()
        .min(b.container.fields.len())
        .max(1) as f32;
    let overlap = informative.iter().map(|p| p.2).sum::<f32>() / denom;
    let confidence = if name > 0.0 {
        0.5 * name + 0.5 * overlap
    } else if informative.len() >= 2 && overlap >= 0.6 {
        0.8 * overlap
    } else {
        return None;
    };
    if confidence < THRESHOLD {
        return None;
    }
    if !informative.is_empty() {
        evidence.push(format!(
            "{} of {} fields align: {}",
            informative.len(),
            denom as usize,
            informative
                .iter()
                .map(|p| format!(
                    "{}~{}",
                    a.container.fields[p.0].name, b.container.fields[p.1].name
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let properties = pairs
        .iter()
        .filter(|p| {
            canonical_property(&a.container.fields[p.0].name)
                != canonical_property(&b.container.fields[p.1].name)
        })
        .map(|p| PropertyMatch {
            a_field: a.container.fields[p.0].name.clone(),
            b_field: b.container.fields[p.1].name.clone(),
            confidence: p.2,
            evidence: p.3.clone(),
        })
        .collect();
    Some(MergeSuggestion {
        a: a.key.clone(),
        b: b.key.clone(),
        confidence,
        evidence,
        properties,
    })
}

/// A proposed identity key for the rows of one container.
#[derive(Clone, Debug, PartialEq)]
pub struct IdentitySuggestion {
    /// `"<source>.<container>"`.
    pub container: String,
    pub columns: Vec<String>,
    pub confidence: f32,
    pub evidence: Vec<String>,
    /// The source itself declares this key (primary key, unique constraint, a
    /// replacing engine's sorting key): a fact, not a guess.
    pub declared: bool,
}

/// Keys for every container: what each source declares, and for the rest the
/// best guess with its evidence. A column that merely matches another
/// container's key (`visitor_id` in a per-device aggregate) is a key only when
/// the container is *about* that thing; in a table of its own events it is a
/// reference, and no key is guessed from it.
pub fn suggest_identities(sources: &[SourceInput]) -> Vec<IdentitySuggestion> {
    let view = crate::system_columns::Business::of(sources);
    let business = view.inputs(sources);
    let sources = &business[..];
    // (class name, single key column, container) for every declared single-column key
    let mut keys: Vec<(String, String, String)> = Vec::new();
    for s in sources {
        for c in &s.meta.containers {
            let (cols, _) = declared_identity_why(c);
            if let [one] = &cols[..] {
                keys.push((
                    class_name_for_container(&c.name),
                    one.clone(),
                    c.name.clone(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    for s in sources {
        for c in &s.meta.containers {
            let container = format!("{}.{}", s.name, c.name);
            let (cols, why) = declared_identity_why(c);
            if !cols.is_empty() {
                out.push(IdentitySuggestion {
                    container,
                    columns: cols,
                    confidence: 1.0,
                    evidence: vec![format!("declared by the source: {why}")],
                    declared: true,
                });
                continue;
            }
            if view.key_cut.contains(&(s.name.to_string(), c.name.clone())) {
                out.push(IdentitySuggestion {
                    container,
                    columns: Vec::new(),
                    confidence: 0.0,
                    evidence: vec![
                        "the source's primary key includes a loader column, so no part of it \
                         is a business key; declare one if rows must update in place"
                            .to_string(),
                    ],
                    declared: false,
                });
                continue;
            }
            // a name read in any case or style (`Cinema_ID`, `ID`, `circuitId`): the physical
            // columns whose snake-case form is `n`
            let named = |n: &str| -> Vec<String> {
                c.fields
                    .iter()
                    .filter(|f| crate::ontology_draft::canonical_property(&f.name) == n)
                    .map(|f| f.name.clone())
                    .collect()
            };
            let tokens = class_tokens(&c.name);
            let last = tokens.last().cloned().unwrap_or_default();
            let own_id = format!("{last}_id");
            let pick = |cols: Vec<String>, confidence: f32, why: String| match &cols[..] {
                [] => None,
                [one] => Some((vec![one.clone()], confidence, vec![why])),
                many => Some((
                    Vec::new(),
                    0.0,
                    vec![format!(
                        "columns {} all read as one name; declare which one is the key",
                        many.join(" and ")
                    )],
                )),
            };
            let guess = (!last.is_empty())
                .then(|| pick(named(&own_id), 0.8, format!("{own_id} is named for this container")))
                .flatten()
                .or_else(|| pick(named("id"), 0.6, "a column named id".to_string()))
                .or_else(|| {
                    keys.iter()
                        .find(|(class, col, owner)| {
                            owner != &c.name
                                && named(&crate::ontology_draft::canonical_property(col)).len() == 1
                                && class_tokens(class).len() < tokens.len()
                                && tokens.starts_with(&class_tokens(class))
                        })
                        .map(|(class, col, owner)| {
                            let own = named(&crate::ontology_draft::canonical_property(col));
                            (
                                own,
                                0.7,
                                vec![format!("{col} is the key of {class} ({owner}); this container is per-{class}")],
                            )
                        })
                });
            match guess {
                Some((columns, confidence, evidence)) => out.push(IdentitySuggestion {
                    container,
                    columns,
                    confidence,
                    evidence,
                    declared: false,
                }),
                None => out.push(IdentitySuggestion {
                    container,
                    columns: Vec::new(),
                    confidence: 0.0,
                    evidence: vec![
                        "no column looks like a key; declare one if rows must update in place"
                            .to_string(),
                    ],
                    declared: false,
                }),
            }
        }
    }
    out
}

/// A proposed link: a column that references another container's key.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkSuggestion {
    pub name: String,
    /// `"<source>.<container>.<column>"`.
    pub from: String,
    pub to: String,
    pub confidence: f32,
    pub evidence: Vec<String>,
    /// What a check against the source's values found. Absent for a link read from names alone
    /// (schema and sample mode), whose output stays exactly the name rule's.
    pub detail: Option<LinkDetail>,
    /// Why no check stands behind a link read from names alone: `incompatible` when the engine
    /// could not compare its columns (text against an integer key), else `not_checked`.
    pub unchecked: Option<String>,
}

/// The policy of a link checked against its source's values.
pub const LINKS_POLICY: &str = "suggest_links/2";

/// What the name rule scores every link it suggests.
pub const NAME_RULE_CONFIDENCE: f32 = 0.7;

/// How many rows of the child one row of the parent can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cardinality {
    OneToOne,
    ManyToOne,
}

impl Cardinality {
    pub fn as_str(self) -> &'static str {
        match self {
            Cardinality::OneToOne => "one_to_one",
            Cardinality::ManyToOne => "many_to_one",
        }
    }
}

/// Whether the values bore a link out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// Every checked child value was found in a complete parent.
    Verified,
    /// The values contradict it (a dangling share above the policy's limit, or a non-unique target).
    Rejected,
    /// Not measured, or measured against too little to say; `reason` says which.
    Unverified,
}

impl LinkStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkStatus::Verified => "verified",
            LinkStatus::Rejected => "rejected",
            LinkStatus::Unverified => "unverified",
        }
    }
}

/// A link's join and what checking it found: names, counts and ratios, never a value.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkDetail {
    /// What the reference means, read from the child's column name (`buyer_id` -> `buyer`).
    pub predicate: String,
    /// The child's columns (`source.container.column`), in the order of `to`.
    pub join_from: Vec<String>,
    /// The parent's key columns.
    pub join_to: Vec<String>,
    /// Absent when the child's rows were not all read.
    pub cardinality: Option<Cardinality>,
    /// Each signal's own score, by name.
    pub signals: Vec<(String, f64)>,
    /// The policy's combination of the signals: a score, not a calibrated confidence.
    pub score: f64,
    pub status: LinkStatus,
    /// Why a link is rejected or unverified (`budget`, `partial_parent`, `types_differ`, ...).
    pub reason: Option<String>,
    /// `in_memory`, `probe` or `none`.
    pub method: String,
    /// Distinct child values checked, and how many of them the parent holds.
    pub checked: u64,
    pub found: Option<u64>,
    /// When the values were read (the discover's time), since data changes without the schema.
    pub observed_at: u64,
}

/// A link as the preview shows it.
pub fn link_json(l: &LinkSuggestion) -> serde_json::Value {
    let mut j = serde_json::json!({"name": l.name, "from": l.from, "to": l.to, "confidence": l.confidence, "evidence": l.evidence});
    if let Some(d) = &l.detail {
        j["predicate"] = d.predicate.clone().into();
        j["join"] = serde_json::json!({"from": d.join_from, "to": d.join_to,
                                       "cardinality": d.cardinality.map(Cardinality::as_str)});
        j["signals"] = d
            .signals
            .iter()
            .map(|(name, score)| serde_json::json!({"name": name, "score": score}))
            .collect();
        j["score"] = d.score.into();
        j["policy_version"] = LINKS_POLICY.into();
        j["verification"] = serde_json::json!({"status": d.status.as_str(), "reason": d.reason,
            "method": d.method, "checked": d.checked, "found": d.found, "observed_at": d.observed_at});
    } else {
        // a link nothing checked says so: being proposed is never being verified
        j["verification"] = serde_json::json!({"status": "unchecked",
            "reason": l.unchecked.as_deref().unwrap_or("not_checked")});
    }
    j
}

/// A link read back from what [`link_json`] wrote; `None` for anything it would not have written.
pub fn link_from_json(j: &serde_json::Value) -> Option<LinkSuggestion> {
    let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let texts =
        |v: &serde_json::Value| -> Option<Vec<String>> { v.as_array()?.iter().map(text).collect() };
    let unchecked = j
        .get("verification")
        .filter(|v| v["status"] == "unchecked")
        .map(|v| text(&v["reason"]))
        .map_or(Ok(None), |r| r.map(Some).ok_or(()))
        .ok()?;
    let detail = match j.get("verification").filter(|_| unchecked.is_none()) {
        None => None,
        Some(v) => {
            let status = match v["status"].as_str()? {
                "verified" => LinkStatus::Verified,
                "rejected" => LinkStatus::Rejected,
                "unverified" => LinkStatus::Unverified,
                _ => return None,
            };
            let cardinality = match &j["join"]["cardinality"] {
                serde_json::Value::Null => None,
                c => Some(match c.as_str()? {
                    "one_to_one" => Cardinality::OneToOne,
                    "many_to_one" => Cardinality::ManyToOne,
                    _ => return None,
                }),
            };
            let signals = j["signals"]
                .as_array()?
                .iter()
                .map(|s| Some((text(&s["name"])?, s["score"].as_f64()?)))
                .collect::<Option<Vec<_>>>()?;
            let found = match &v["found"] {
                serde_json::Value::Null => None,
                f => Some(f.as_u64()?),
            };
            let reason = match &v["reason"] {
                serde_json::Value::Null => None,
                r => Some(text(r)?),
            };
            Some(LinkDetail {
                predicate: text(&j["predicate"])?,
                join_from: texts(&j["join"]["from"])?,
                join_to: texts(&j["join"]["to"])?,
                cardinality,
                signals,
                score: j["score"].as_f64()?,
                status,
                reason,
                method: text(&v["method"])?,
                checked: v["checked"].as_u64()?,
                found,
                observed_at: v["observed_at"].as_u64()?,
            })
        }
    };
    Some(LinkSuggestion {
        name: text(&j["name"])?,
        from: text(&j["from"])?,
        to: text(&j["to"])?,
        confidence: j["confidence"].as_f64()? as f32,
        evidence: texts(&j["evidence"])?,
        detail,
        unchecked,
    })
}

/// Columns that look like references to another container's key, from the keys
/// the sources declare plus any the owner declares (`"source.container"` ->
/// columns). A column matches when it has the key's own name, or is named
/// `<thing>_id` for the container whose class is `<Thing>`. A container's own key
/// is never linked to itself.
pub fn suggest_links(
    sources: &[SourceInput],
    identities: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<LinkSuggestion> {
    let view = crate::system_columns::Business::of(sources);
    let business = view.inputs(sources);
    let sources = &business[..];
    // (container key "src.container", class, class snake, key column)
    let mut targets: Vec<(String, String, String, String)> = Vec::new();
    for s in sources {
        for c in &s.meta.containers {
            let key = format!("{}.{}", s.name, c.name);
            let cols = identities
                .get(&key)
                .cloned()
                .unwrap_or_else(|| declared_identity_why(c).0);
            if let [one] = &cols[..] {
                let class = class_name_for_container(&c.name);
                targets.push((key, canonical_property(&class), class, one.clone()));
            }
        }
    }
    let field_of = |container: &str, col: &str| {
        sources
            .iter()
            .flat_map(|s| s.meta.containers.iter().map(move |c| (s, c)))
            .find(|(s, c)| format!("{}.{}", s.name, c.name) == container)
            .and_then(|(_, c)| c.fields.iter().find(|f| f.name == col))
    };
    let mut out: Vec<LinkSuggestion> = Vec::new();
    for s in sources {
        for c in &s.meta.containers {
            let from_key = format!("{}.{}", s.name, c.name);
            let mut used: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            for f in &c.fields {
                let hit = targets
                    .iter()
                    .find(|(k, _, _, col)| k != &from_key && col == &f.name)
                    .map(|t| (t, format!("{} is the key of {} ({})", f.name, t.2, t.0)))
                    .or_else(|| {
                        targets
                            .iter()
                            .find(|(k, snake, _, _)| {
                                k != &from_key && f.name == format!("{snake}_id")
                            })
                            .map(|t| {
                                (
                                    t,
                                    format!(
                                        "{} names the key of {} ({}.{})",
                                        f.name, t.2, t.0, t.3
                                    ),
                                )
                            })
                    });
                let Some(((to_key, snake, _, to_col), why)) = hit else {
                    continue;
                };
                let mut name = format!("for_{snake}");
                if !used.insert(name.clone()) {
                    name = format!("for_{snake}_{}", f.name);
                    used.insert(name.clone());
                }
                let incompatible = field_of(to_key, to_col)
                    .is_some_and(|k| !crate::link_candidates::comparable(f, k));
                out.push(LinkSuggestion {
                    name,
                    from: format!("{from_key}.{}", f.name),
                    to: format!("{to_key}.{to_col}"),
                    confidence: NAME_RULE_CONFIDENCE,
                    evidence: vec![why],
                    detail: None,
                    unchecked: Some(
                        if incompatible {
                            "incompatible"
                        } else {
                            "not_checked"
                        }
                        .into(),
                    ),
                });
            }
        }
    }
    out.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then(a.from.cmp(&b.from))
    });
    out
}

/// Containers of different sources that look like one concept, best first.
///
/// shortcut: candidate pairs come from equal/synonym class names or from two or
/// more shared exact field names (names shared by 200+ containers are skipped),
/// not from comparing every pair - bounded for thousands of containers; a pair
/// that is similar only through contained field names needs a name signal too.
pub fn suggest_merges(sources: &[SourceInput]) -> Vec<MergeSuggestion> {
    suggest_merges_counted(sources).0
}

/// [`suggest_merges`], and how many suggestions past the cap of 200 were left out.
pub fn suggest_merges_counted(sources: &[SourceInput]) -> (Vec<MergeSuggestion>, usize) {
    let view = crate::system_columns::Business::of(sources);
    let business = view.inputs(sources);
    let sources = &business[..];
    let items: Vec<Item> = sources
        .iter()
        .flat_map(|s| {
            s.meta.containers.iter().map(move |c| Item {
                key: format!("{}.{}", s.name, c.name),
                source: s.name,
                container: c,
                class_tokens: class_tokens(&c.name),
            })
        })
        .collect();
    let mut by_class: BTreeMap<&[String], Vec<usize>> = BTreeMap::new();
    let mut by_field: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, it) in items.iter().enumerate() {
        by_class.entry(&it.class_tokens).or_default().push(i);
        for f in &it.container.fields {
            if !f.is_primary_key {
                by_field
                    .entry(canonical_property(&f.name))
                    .or_default()
                    .push(i);
            }
        }
    }
    let mut candidates: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut add_group = |group: &[usize]| {
        for (x, &i) in group.iter().enumerate() {
            for &j in &group[x + 1..] {
                if items[i].source != items[j].source {
                    candidates.insert((i.min(j), i.max(j)));
                }
            }
        }
    };
    by_class
        .values()
        .filter(|g| g.len() <= TOO_COMMON)
        .for_each(|g| add_group(g));
    let mut shared: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for g in by_field.values().filter(|g| g.len() <= TOO_COMMON) {
        let mut g = g.clone();
        g.dedup();
        for (x, &i) in g.iter().enumerate() {
            for &j in &g[x + 1..] {
                if items[i].source != items[j].source {
                    *shared.entry((i.min(j), i.max(j))).or_default() += 1;
                }
            }
        }
    }
    candidates.extend(shared.into_iter().filter(|(_, n)| *n >= 2).map(|(p, _)| p));

    let mut out: Vec<MergeSuggestion> = candidates
        .into_iter()
        .filter_map(|(i, j)| score_pair(&items[i], &items[j]))
        .collect();
    out.sort_by(|x, y| {
        y.confidence
            .total_cmp(&x.confidence)
            .then(x.a.cmp(&y.a))
            .then(x.b.cmp(&y.b))
    });
    let cut = out.len().saturating_sub(MAX_SUGGESTIONS);
    out.truncate(MAX_SUGGESTIONS);
    (out, cut)
}

/// What the ontology already holds, in the terms the preview speaks (`source.container`):
/// keys, links and assertions of the mappings, so the page can tell a declaration that is
/// pending from one that is published (and so cannot be removed from the preview).
pub fn published_view(existing: Option<&Value>, inputs: &[SourceInput]) -> Value {
    let empty = Vec::new();
    let mappings = existing
        .and_then(|o| o["mappings"].as_array())
        .unwrap_or(&empty);
    let key_of = |source: &str, ty: &str| {
        inputs
            .iter()
            .find(|s| s.name == source)
            .and_then(|s| {
                s.meta
                    .containers
                    .iter()
                    .find(|c| crate::physical_type(s.name, &c.name) == ty)
            })
            .map(|c| format!("{source}.{}", c.name))
    };
    let (mut identities, mut links, mut assertions) =
        (serde_json::Map::new(), Vec::new(), Vec::new());
    for s in inputs {
        for c in &s.meta.containers {
            let Some(m) = mappings.iter().find(|m| {
                m["source"] == s.name
                    && m["physical_type"] == crate::physical_type(s.name, &c.name).as_str()
            }) else {
                continue;
            };
            let here = format!("{}.{}", s.name, c.name);
            if m["identity"].as_array().is_some_and(|i| !i.is_empty()) {
                identities.insert(here.clone(), m["identity"].clone());
            }
            for l in m["links"].as_array().unwrap_or(&empty) {
                let to = key_of(
                    l["target_source"].as_str().unwrap_or(""),
                    l["target_type"].as_str().unwrap_or(""),
                );
                if let (Some(to), Some(col)) = (to, l["column"].as_str()) {
                    links.push(json!({"name": l["name"], "from": format!("{here}.{col}"),
                                      "to": format!("{to}.{}", l["target_column"].as_str().unwrap_or(""))}));
                }
            }
            for a in m["asserts"].as_array().unwrap_or(&empty) {
                if let Some(col) = a["key_column"].as_str() {
                    assertions.push(json!({"from": format!("{here}.{col}"), "class": a["class"],
                                           "properties": a["properties"], "rank": a["rank"]}));
                }
            }
        }
    }
    json!({"identities": identities, "links": links, "assertions": assertions})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector_bridge::{discover_connector_schema, ConnectorMetadata};

    type Col = (&'static str, &'static str, bool, bool, bool);
    const ID: Col = ("id", "integer", true, false, true);

    fn meta(kind: &str, label: &str, tables: &[(&str, &[Col])]) -> ConnectorMetadata {
        discover_connector_schema(kind, label, tables, &[])
    }

    fn suggest(a: &ConnectorMetadata, b: &ConnectorMetadata) -> Vec<MergeSuggestion> {
        suggest_merges(&[
            SourceInput {
                name: "crm",
                kind: "postgres",
                meta: a,
                admit: &crate::NO_ADMIT,
            },
            SourceInput {
                name: "shop",
                kind: "mongodb",
                meta: b,
                admit: &crate::NO_ADMIT,
            },
        ])
    }

    /// Past the cap, the suggestions kept are the best by score then name, and how many were cut
    /// is said, never dropped silently.
    #[test]
    fn merges_past_the_cap_are_counted_not_dropped_silently() {
        let cols: &[Col] = &[
            ID,
            ("total", "integer", false, false, true),
            ("note", "text", false, false, true),
        ];
        let metas: Vec<ConnectorMetadata> = (0..21)
            .map(|i| meta("postgres", &format!("s{i:02}"), &[("orders", cols)]))
            .collect();
        let names: Vec<String> = (0..21).map(|i| format!("s{i:02}")).collect();
        let inputs: Vec<SourceInput> = names
            .iter()
            .zip(&metas)
            .map(|(n, m)| SourceInput {
                name: n,
                kind: "postgres",
                meta: m,
                admit: &crate::NO_ADMIT,
            })
            .collect();
        let (kept, cut) = suggest_merges_counted(&inputs);
        assert_eq!((kept.len(), cut), (200, 210 - 200));
        assert_eq!(kept, suggest_merges(&inputs));
    }

    fn crm() -> ConnectorMetadata {
        meta(
            "postgres",
            "crm",
            &[
                (
                    "customers",
                    &[
                        ID,
                        ("email", "text", false, false, true),
                        ("tier", "text", false, true, false),
                        ("created_at", "timestamptz", false, true, false),
                    ],
                ),
                (
                    "orders",
                    &[
                        ID,
                        ("customer_id", "integer", false, false, false),
                        ("total", "numeric", false, false, false),
                    ],
                ),
            ],
        )
    }

    // ---- identity-key suggestions ----

    fn device_intel() -> ConnectorMetadata {
        let mut m = meta(
            "clickhouse",
            "olap",
            &[
                (
                    "devices",
                    &[
                        ("visitor_id", "String", false, false, false),
                        ("risk_score", "Float32", false, false, false),
                    ],
                ),
                (
                    "device_activity",
                    &[
                        ("visitor_id", "String", false, false, false),
                        ("visit_count", "UInt64", false, false, false),
                    ],
                ),
                (
                    "risk_decisions",
                    &[
                        ("decision_id", "String", false, false, false),
                        ("visitor_id", "String", false, false, false),
                        ("account_id", "String", false, false, false),
                    ],
                ),
                (
                    "visits",
                    &[
                        ("request_id", "String", false, false, false),
                        ("visitor_id", "String", false, false, false),
                        ("ts", "DateTime", false, false, false),
                    ],
                ),
            ],
        );
        m.containers[0]
            .properties
            .insert("engine".into(), "ReplacingMergeTree".into());
        m.containers[0]
            .properties
            .insert("sorting_key".into(), "visitor_id".into());
        m
    }

    fn id_sug(m: &ConnectorMetadata) -> std::collections::BTreeMap<String, IdentitySuggestion> {
        suggest_identities(&[SourceInput {
            name: "olap",
            kind: "clickhouse",
            meta: m,
            admit: &crate::NO_ADMIT,
        }])
        .into_iter()
        .map(|s| (s.container.clone(), s))
        .collect()
    }

    // ---- link suggestions ----

    fn case_study() -> (ConnectorMetadata, ConnectorMetadata) {
        let mut ch = meta(
            "clickhouse",
            "olap",
            &[
                (
                    "devices",
                    &[
                        ("visitor_id", "String", false, false, false),
                        ("risk", "Float32", false, false, false),
                    ],
                ),
                (
                    "device_accounts",
                    &[
                        ("visitor_id", "String", false, false, false),
                        ("account_id", "String", false, false, false),
                        ("visits", "UInt64", false, false, false),
                    ],
                ),
                (
                    "visits",
                    &[
                        ("request_id", "String", false, false, false),
                        ("visitor_id", "String", false, false, false),
                        ("account_id", "String", false, false, false),
                    ],
                ),
            ],
        );
        ch.containers[0]
            .properties
            .insert("engine".into(), "ReplacingMergeTree".into());
        ch.containers[0]
            .properties
            .insert("sorting_key".into(), "visitor_id".into());
        let pg = meta(
            "postgres",
            "crm",
            &[(
                "accounts",
                &[
                    ("id", "text", true, false, true),
                    ("email", "text", false, false, false),
                ],
            )],
        );
        (ch, pg)
    }

    fn link_sug(ch: &ConnectorMetadata, pg: &ConnectorMetadata) -> Vec<LinkSuggestion> {
        suggest_links(
            &[
                SourceInput {
                    name: "olap",
                    kind: "clickhouse",
                    meta: ch,
                    admit: &crate::NO_ADMIT,
                },
                SourceInput {
                    name: "crm",
                    kind: "postgres",
                    meta: pg,
                    admit: &crate::NO_ADMIT,
                },
            ],
            &std::collections::BTreeMap::new(),
        )
    }

    #[test]
    fn links_are_suggested_from_keys_across_sources_with_evidence() {
        let (ch, pg) = case_study();
        let s = link_sug(&ch, &pg);
        let by = |from: &str| {
            s.iter()
                .find(|l| l.from == from)
                .unwrap_or_else(|| panic!("no link from {from}: {s:?}"))
        };
        // the same name as another container's key
        let dev = by("olap.device_accounts.visitor_id");
        assert_eq!(
            (dev.to.as_str(), dev.name.as_str()),
            ("olap.devices.visitor_id", "for_device")
        );
        assert!(
            dev.confidence >= 0.7 && dev.evidence.iter().any(|e| e.contains("key of Device")),
            "{dev:?}"
        );
        // <thing>_id names another container's single-column key, in ANOTHER SOURCE
        let acct = by("olap.device_accounts.account_id");
        assert_eq!(
            (acct.to.as_str(), acct.name.as_str()),
            ("crm.accounts.id", "for_account")
        );
        assert!(
            acct.evidence.iter().any(|e| e.contains("Account")),
            "{acct:?}"
        );
        // the raw telemetry gets them too (a customer may import it elsewhere)
        assert_eq!(by("olap.visits.visitor_id").to, "olap.devices.visitor_id");
    }

    #[test]
    fn a_containers_own_key_is_never_linked_to_itself_and_columns_nobody_keys_are_left_alone() {
        let (ch, pg) = case_study();
        let s = link_sug(&ch, &pg);
        assert!(s.iter().all(|l| l.from.rsplit_once('.').map(|x| x.0) != l.to.rsplit_once('.').map(|x| x.0)), "{s:?}");
        assert!(
            s.iter().all(|l| !l.from.ends_with(".risk")
                && !l.from.ends_with(".visits")
                && !l.from.ends_with(".request_id")),
            "{s:?}"
        );
        // the owner can also make a container's column a target by declaring its key
        let ids: std::collections::BTreeMap<String, Vec<String>> =
            [("olap.visits".to_string(), vec!["request_id".to_string()])].into();
        let with = suggest_links(
            &[
                SourceInput {
                    name: "olap",
                    kind: "clickhouse",
                    meta: &ch,
                    admit: &crate::NO_ADMIT,
                },
                SourceInput {
                    name: "crm",
                    kind: "postgres",
                    meta: &pg,
                    admit: &crate::NO_ADMIT,
                },
            ],
            &ids,
        );
        assert!(with
            .iter()
            .all(|l| l.to != "olap.visits.request_id" || l.from != "olap.visits.request_id"));
        // deterministic and ordered best-first
        assert_eq!(link_sug(&ch, &pg), link_sug(&ch, &pg));
        assert!(s.windows(2).all(|w| w[0].confidence >= w[1].confidence));
    }

    #[test]
    fn identity_suggestions_separate_a_key_from_a_reference() {
        let s = id_sug(&device_intel());
        // what the source declares is reported as declared, at full confidence
        let d = &s["olap.devices"];
        assert!(
            d.declared && d.columns == ["visitor_id"] && d.confidence == 1.0,
            "{d:?}"
        );
        assert!(
            d.evidence.iter().any(|e| e.contains("replacing")),
            "{:?}",
            d.evidence
        );
        // a per-device aggregate is keyed by the device's key, and says why
        let a = &s["olap.device_activity"];
        assert!(!a.declared && a.columns == ["visitor_id"], "{a:?}");
        assert!(
            a.evidence.iter().any(|e| e.contains("Device")),
            "{:?}",
            a.evidence
        );
        // visitor_id is only a REFERENCE in risk_decisions: its own <thing>_id is the key
        let r = &s["olap.risk_decisions"];
        assert_eq!(r.columns, ["decision_id"], "{r:?}");
        // a table with a foreign-key-like column and no key of its own gets no guess
        let v = &s["olap.visits"];
        assert!(v.columns == ["request_id"] || v.columns.is_empty(), "{v:?}");
        assert!(v.confidence < 1.0 && !v.declared);
        assert!(
            !v.columns.contains(&"visitor_id".to_string()),
            "visitor_id is not unique in visits"
        );
    }

    /// A key named in any case or style is found (`Cinema_ID`, `ID`, `circuitId`), named by its
    /// physical column, and stays a proposal; two columns that read as one name (`_id` and
    /// `id`) are not guessed between.
    #[test]
    fn key_names_are_read_in_any_case_and_style() {
        let m = meta(
            "clickhouse",
            "olap",
            &[
                (
                    "cinema",
                    &[
                        ("Cinema_ID", "String", false, false, false),
                        ("name", "String", false, true, false),
                    ],
                ),
                ("circuits", &[("circuitId", "String", false, false, false)]),
                ("things", &[("ID", "String", false, false, false)]),
                // two business spellings of id compete (`_id` would not: AIKOQL-005 reserves it
                // outside MongoDB, see `a_reserved_id_does_not_compete_with_id`)
                (
                    "docs",
                    &[
                        ("Id", "String", false, false, false),
                        ("id", "String", false, true, false),
                    ],
                ),
            ],
        );
        let s = id_sug(&m);
        for (c, col) in [
            ("olap.cinema", "Cinema_ID"),
            ("olap.circuits", "circuitId"),
            ("olap.things", "ID"),
        ] {
            let g = &s[c];
            assert_eq!(g.columns, [col], "{g:?}");
            assert!(
                !g.declared && g.confidence < 1.0,
                "a name is a guess: {g:?}"
            );
        }
        let d = &s["olap.docs"];
        assert!(
            d.columns.is_empty(),
            "two columns read as id: no guess: {d:?}"
        );
        assert!(
            d.evidence
                .iter()
                .any(|e| e.contains("Id") && e.contains("id")),
            "{d:?}"
        );
    }

    #[test]
    fn a_reserved_id_does_not_compete_with_id() {
        // before AIKOQL-005 a ClickHouse `_id` next to `id` made the guess ambiguous; `_id` is a
        // loader's column there, so `id` is the guess and `_id` is reported as left out
        let m = meta(
            "clickhouse",
            "olap",
            &[(
                "docs",
                &[
                    ("_id", "String", false, false, false),
                    ("id", "String", false, true, false),
                ],
            )],
        );
        assert_eq!(id_sug(&m)["olap.docs"].columns, ["id"]);
    }

    #[test]
    fn identity_suggestions_are_deterministic_and_only_for_discovered_containers() {
        let m = device_intel();
        assert_eq!(
            suggest_identities(&[SourceInput {
                name: "olap",
                kind: "clickhouse",
                meta: &m,
                admit: &crate::NO_ADMIT
            }]),
            suggest_identities(&[SourceInput {
                name: "olap",
                kind: "clickhouse",
                meta: &m,
                admit: &crate::NO_ADMIT
            }])
        );
        let empty = meta("clickhouse", "olap", &[("t", &[])]);
        assert!(
            id_sug(&empty)["olap.t"].columns.is_empty(),
            "no columns: nothing to suggest"
        );
    }

    #[test]
    fn synonym_names_with_aligned_fields_are_suggested_with_evidence() {
        let shop = meta(
            "mongodb",
            "shop",
            &[(
                "clients",
                &[
                    ("_id", "ObjectId", true, false, true),
                    ("email_address", "String", false, false, false),
                    ("age", "Int32", false, true, false),
                ],
            )],
        );
        let s = suggest(&crm(), &shop);
        assert_eq!(s.len(), 1, "{s:?}");
        let m = &s[0];
        assert_eq!(
            (m.a.as_str(), m.b.as_str()),
            ("crm.customers", "shop.clients")
        );
        assert!(
            m.confidence >= 0.5 && m.confidence < 1.0,
            "{}",
            m.confidence
        );
        assert!(
            m.evidence
                .iter()
                .any(|e| e.contains("customer") && e.contains("client")),
            "{:?}",
            m.evidence
        );
        // the email pair needs an alignment; id/_id already share a canonical name
        assert_eq!(m.properties.len(), 1, "{:?}", m.properties);
        assert_eq!(
            (
                m.properties[0].a_field.as_str(),
                m.properties[0].b_field.as_str()
            ),
            ("email", "email_address")
        );
        assert!(!m.properties[0].evidence.is_empty());
    }

    #[test]
    fn identical_class_names_with_identical_fields_are_a_confident_suggestion() {
        let other = meta(
            "mongodb",
            "shop",
            &[(
                "customers",
                &[
                    ID,
                    ("email", "text", false, false, true),
                    ("tier", "text", false, true, false),
                ],
            )],
        );
        let s = suggest(&crm(), &other);
        assert_eq!(s.len(), 1);
        assert!(s[0].confidence >= 0.8, "{}", s[0].confidence);
        assert!(
            s[0].properties.is_empty(),
            "nothing to align: names already agree"
        );
    }

    #[test]
    fn unrelated_containers_are_not_suggested() {
        let shop = meta(
            "mongodb",
            "shop",
            &[
                (
                    "products",
                    &[
                        ID,
                        ("sku", "text", false, false, true),
                        ("price", "numeric", false, false, false),
                    ],
                ),
                ("sessions", &[ID, ("token", "text", false, false, false)]),
            ],
        );
        assert!(suggest(&crm(), &shop).is_empty());
    }

    #[test]
    fn a_shared_primary_key_name_alone_is_not_evidence() {
        // every table has an `id`: orders/clients must not be suggested for that
        let shop = meta(
            "mongodb",
            "shop",
            &[(
                "clients",
                &[
                    ("_id", "ObjectId", true, false, true),
                    ("note", "String", false, true, false),
                ],
            )],
        );
        let only_orders = meta(
            "postgres",
            "crm",
            &[("orders", &[ID, ("total", "numeric", false, false, false)])],
        );
        assert!(suggest(&only_orders, &shop).is_empty());
    }

    #[test]
    fn containers_of_one_source_are_never_paired() {
        let m = meta(
            "postgres",
            "crm",
            &[
                ("customers", &[ID, ("email", "text", false, false, true)]),
                (
                    "clients",
                    &[ID, ("email_address", "text", false, false, true)],
                ),
            ],
        );
        let s = suggest_merges(&[SourceInput {
            name: "crm",
            kind: "postgres",
            meta: &m,
            admit: &crate::NO_ADMIT,
        }]);
        assert!(s.is_empty(), "{s:?}");
    }

    #[test]
    fn id_is_not_matched_to_a_foreign_key_that_merely_contains_it() {
        // customer_id (a foreign key in orders) is not the identity of clients
        let a = meta(
            "postgres",
            "crm",
            &[(
                "orders",
                &[ID, ("customer_id", "integer", false, false, false)],
            )],
        );
        let b = meta(
            "mongodb",
            "shop",
            &[(
                "clients",
                &[
                    ("_id", "ObjectId", true, false, true),
                    ("customer_ref", "String", false, true, false),
                ],
            )],
        );
        let s = suggest(&a, &b);
        assert!(
            s.iter().all(|m| m
                .properties
                .iter()
                .all(|p| p.a_field != "customer_id" || p.b_field != "_id")),
            "{s:?}"
        );
    }

    #[test]
    fn suggestions_are_deterministic_ordered_and_bounded() {
        let a = crm();
        let b = meta(
            "mongodb",
            "shop",
            &[
                ("customers", &[ID, ("email", "text", false, false, true)]),
                (
                    "clients",
                    &[
                        ID,
                        ("email_address", "text", false, false, true),
                        ("tier", "text", false, true, false),
                    ],
                ),
            ],
        );
        let first = suggest(&a, &b);
        for _ in 0..5 {
            assert_eq!(suggest(&a, &b), first);
        }
        assert!(first.windows(2).all(|w| w[0].confidence >= w[1].confidence));
        assert!(first.len() >= 2);
    }

    #[test]
    fn mismatched_value_types_lower_the_property_confidence() {
        let a = meta(
            "postgres",
            "crm",
            &[("customers", &[ID, ("age", "integer", false, true, false)])],
        );
        let same = meta(
            "mongodb",
            "shop",
            &[("customers", &[ID, ("age", "integer", false, true, false)])],
        );
        let diff = meta(
            "mongodb",
            "shop",
            &[("customers", &[ID, ("age", "text", false, true, false)])],
        );
        let (s1, s2) = (suggest(&a, &same), suggest(&a, &diff));
        assert!(
            s1[0].confidence > s2[0].confidence,
            "{} vs {}",
            s1[0].confidence,
            s2[0].confidence
        );
    }
}
