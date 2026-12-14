//! How one ontology version differs from the one before it, and what that means for its readers.
//!
//! [`classify`] compares two definitions element by element and grades each change as patch (a
//! documentation or metadata correction), minor (something added) or major (something removed or
//! changed in meaning). The grade is computed, never taken from a caller, and it fails closed: a
//! change this server cannot judge, such as one to a key it does not know, is major.
//!
//! A change names its section, its element and the fields that changed, never a stored value, so a
//! report can be shown to any reader of the ontology.

use super::definitions::{ConstraintCheck, SemanticRef};
use super::diagnostics::Diagnostic;
use super::metric::MetricExpr;
use super::ontology::{class_terms, OntologyDef};
use crate::{PropertyMap, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// How much a change matters to a reader of the previous version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    Patch,
    Minor,
    Major,
}

/// What happened to an element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

/// One changed element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub section: &'static str,
    pub element: String,
    pub kind: ChangeKind,
    pub level: Level,
    /// The fields of a changed element whose content differs.
    pub fields: Vec<String>,
    /// An alias or the element holding one went away, so an old name stops resolving.
    pub alias_removed: bool,
}

/// Every change between two versions, in a fixed order, and the largest level among them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evolution {
    pub changes: Vec<Change>,
    pub level: Option<Level>,
}

/// The top-level keys compared as one value each, with the level a change to them has.
const SCALARS: &[(&str, Level)] = &[
    ("namespace", Level::Major),
    ("version", Level::Patch),
    ("origin", Level::Patch),
    ("origin_inferred", Level::Patch),
];

/// Top-level keys that say how a version was stored or numbered, not what it means.
const NOT_COMPARED: &[&str] = &["schema_version", "semantic_version"];

/// The sections of elements, in report order, each with the keys that identify an element.
const SECTIONS: &[(&str, &[&str])] = &[
    ("classes", &["name"]),
    ("property_defs", &["name"]),
    ("relationships", &["name", "domain"]),
    ("mappings", &["source", "class"]),
    ("terms", &["id"]),
    ("metrics", &["id"]),
    ("dimensions", &["id"]),
    ("rules", &["id"]),
    ("constraints", &["id"]),
    ("crosswalks", &[]),
];

/// Fields that document an element without changing what it means.
const DOC_FIELDS: &[&str] = &["description", "label", "evidence_refs", "certification"];

/// The display name of an element whose identity is its `id`.
const NAMED_BY_ID: &[&str] = &["metrics", "dimensions", "rules"];

/// List fields a reader of the old version is unaffected by growing.
const ADDITIVE_LISTS: &[(&str, &str)] = &[
    ("classes", "properties"),
    ("terms", "aliases"),
    ("metrics", "aliases"),
    ("metrics", "dimensions"),
    ("dimensions", "aliases"),
];

/// Compare two versions of one ontology.
///
/// A class renamed with its old name kept by a term (a class `X` gone, a new class `Y`, and a term
/// whose label or alias is `X` meaning `Y`) is graded by what else changed: the old version with
/// every reference to `X` moved to `Y` is compared with the new one, and a change the move
/// accounts for grades minor. The old class stays among the changes, so its readers are found.
pub fn classify(old: &OntologyDef, new: &OntologyDef) -> Evolution {
    let real = compare(old, new);
    let renames = renames(old, new);
    if renames.is_empty() {
        return still_named(real, old, new);
    }
    let mut moved = old.clone();
    for (from, to) in &renames {
        rename_class(&mut moved, from, to);
    }
    let left = still_named(compare(&moved, new), &moved, new);
    let key = |c: &Change| (c.section, c.element.clone());
    let residual: BTreeSet<_> = left.changes.iter().map(key).collect();
    let mut changes = left.changes;
    changes.extend(
        real.changes
            .into_iter()
            .filter(|c| !residual.contains(&key(c)))
            .map(|c| Change {
                level: c.level.min(Level::Minor),
                ..c
            }),
    );
    sorted(changes)
}

/// A removed class term every text of which still names the same class in `new` (as that class's
/// own name or another term's) breaks no query: graded minor.
fn still_named(mut e: Evolution, old: &OntologyDef, new: &OntologyDef) -> Evolution {
    let terms = class_terms(new);
    let class_named = |text: &str| match new.classes.get_key_value(text) {
        Some((name, _)) => Some(name.as_str()),
        None => terms.get(text).map(|(class, _)| class.as_str()),
    };
    let mut changed = false;
    for c in &mut e.changes {
        if c.section != "terms" || c.kind != ChangeKind::Removed {
            continue;
        }
        let mut same_id = old.terms.iter().filter(|t| t.id == c.element);
        let (Some(t), None) = (same_id.next(), same_id.next()) else {
            continue;
        };
        let SemanticRef::Class(class) = &t.refers_to else {
            continue;
        };
        let mut texts = std::iter::once(&t.label).chain(t.aliases.iter().map(|a| &a.text));
        if texts.all(|x| class_named(x) == Some(class.as_str())) {
            c.level = Level::Minor;
            c.alias_removed = false;
            changed = true;
        }
    }
    if changed {
        e.level = e.changes.iter().map(|c| c.level).max();
    }
    e
}

/// `(old name, new name)` of every mapped class renamed with a term keeping its old name. A class
/// folded into one that already existed, or two folded into one, is no rename.
fn renames(old: &OntologyDef, new: &OntologyDef) -> Vec<(String, String)> {
    let mut found: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for t in &new.terms {
        let SemanticRef::Class(to) = &t.refers_to else {
            continue;
        };
        let texts = std::iter::once(&t.label).chain(t.aliases.iter().map(|a| &a.text));
        for from in texts {
            // a class no source is mapped to keeps its objects under its own name: renamed, the
            // old name would resolve to a type holding none of them
            let mapped = old.mappings.iter().any(|m| m.class == *from);
            if mapped && old.classes.contains_key(from) && !new.classes.contains_key(from) {
                found.entry(from).or_default().insert(to);
            }
        }
    }
    let mut targets: BTreeMap<&str, usize> = BTreeMap::new();
    for to in found.values().flatten() {
        *targets.entry(to).or_default() += 1;
    }
    found
        .into_iter()
        .filter_map(|(from, to)| {
            let [to] = to.into_iter().collect::<Vec<_>>()[..] else {
                return None;
            };
            let fresh = new.classes.contains_key(to) && !old.classes.contains_key(to);
            (fresh && targets[to] == 1).then(|| (from.to_string(), to.to_string()))
        })
        .collect()
}

/// Every reference to class `from` in `d` made to `to`.
fn rename_class(d: &mut OntologyDef, from: &str, to: &str) {
    let fix = |c: &mut String| {
        if c == from {
            *c = to.to_string();
        }
    };
    let fix_opt = |c: &mut Option<String>| {
        if let Some(c) = c {
            fix(c);
        }
    };
    if let Some(mut c) = d.classes.remove(from) {
        c.name = to.to_string();
        d.classes.insert(to.to_string(), c);
    }
    for c in d.classes.values_mut() {
        fix_opt(&mut c.parent);
    }
    d.relationships = std::mem::take(&mut d.relationships)
        .into_values()
        .map(|mut r| {
            fix_opt(&mut r.domain);
            fix_opt(&mut r.range);
            ((r.name.clone(), r.domain.clone()), r)
        })
        .collect();
    for m in &mut d.mappings {
        fix(&mut m.class);
        m.asserts.iter_mut().for_each(|a| fix(&mut a.class));
    }
    let fix_ref = |r: &mut SemanticRef| match r {
        SemanticRef::Class(c) | SemanticRef::Property { class: c, .. } => fix(c),
        SemanticRef::Relationship { domain, .. } => fix_opt(domain),
        SemanticRef::Metric(_) | SemanticRef::Dimension(_) => {}
    };
    for t in &mut d.terms {
        fix_ref(&mut t.refers_to);
    }
    for m in &mut d.metrics {
        fix_expr(&mut m.expression, &fix);
        m.filters.iter_mut().for_each(|e| fix_expr(e, &fix));
        m.grain.iter_mut().for_each(fix_ref);
        if let Some(t) = &mut m.time {
            fix_ref(&mut t.time);
        }
    }
    for dim in &mut d.dimensions {
        fix_ref(&mut dim.property);
        dim.levels.iter_mut().for_each(|l| fix_ref(&mut l.property));
    }
    for r in &mut d.rules {
        fix_ref(&mut r.applies_to);
    }
    for c in &mut d.constraints {
        match &mut c.check {
            ConstraintCheck::AllowedValues { property, .. }
            | ConstraintCheck::Required { property }
            | ConstraintCheck::Range { property, .. } => fix_ref(property),
            ConstraintCheck::MaxCardinality { relationship, .. } => fix_ref(relationship),
            ConstraintCheck::Unique { class, .. } | ConstraintCheck::RequiresMapping { class } => {
                fix(class)
            }
        }
    }
}

fn fix_expr(e: &mut MetricExpr, fix: &impl Fn(&mut String)) {
    match e {
        MetricExpr::Property { class, .. } => fix(class),
        MetricExpr::Literal { .. } | MetricExpr::Metric(_) => {}
        MetricExpr::Arith { left, right, .. } | MetricExpr::Compare { left, right, .. } => {
            fix_expr(left, fix);
            fix_expr(right, fix);
        }
        MetricExpr::And(xs) | MetricExpr::Or(xs) => xs.iter_mut().for_each(|x| fix_expr(x, fix)),
        MetricExpr::Not(x) => fix_expr(x, fix),
        MetricExpr::If {
            cond,
            then,
            otherwise,
        } => {
            fix_expr(cond, fix);
            fix_expr(then, fix);
            fix_expr(otherwise, fix);
        }
        MetricExpr::Agg { arg, filter, .. } => {
            fix_expr(arg, fix);
            if let Some(f) = filter {
                fix_expr(f, fix);
            }
        }
        MetricExpr::Call { args, .. } => args.iter_mut().for_each(|x| fix_expr(x, fix)),
    }
}

/// Every change between two versions, element by element.
fn compare(old: &OntologyDef, new: &OntologyDef) -> Evolution {
    let (old, new) = (old.to_property_map(), new.to_property_map());
    let mut changes = Vec::new();
    for (key, level) in SCALARS {
        if old.get(*key) != new.get(*key) {
            changes.push(Change {
                section: key,
                element: key.to_string(),
                kind: ChangeKind::Changed,
                level: *level,
                fields: vec![],
                alias_removed: false,
            });
        }
    }
    for (section, id_keys) in SECTIONS {
        let (before, after) = (
            elements(&old, section, id_keys),
            elements(&new, section, id_keys),
        );
        for (id, was) in &before {
            match after.get(id) {
                None => changes.push(Change {
                    section,
                    element: id.clone(),
                    kind: ChangeKind::Removed,
                    level: Level::Major,
                    fields: vec![],
                    alias_removed: has_aliases(was) || names_a_class(section, was),
                }),
                Some(now) if now != was => changes.push(changed(section, id, was, now)),
                Some(_) => {}
            }
        }
        for id in after.keys().filter(|id| !before.contains_key(*id)) {
            changes.push(Change {
                section,
                element: id.clone(),
                kind: ChangeKind::Added,
                level: Level::Minor,
                fields: vec![],
                alias_removed: false,
            });
        }
    }
    // a key this server does not know may carry meaning: any change to it is major
    let known = |k: &str| {
        SCALARS.iter().any(|(s, _)| *s == k)
            || NOT_COMPARED.contains(&k)
            || SECTIONS.iter().any(|(s, _)| *s == k)
    };
    let unknown: BTreeSet<&String> = old.keys().chain(new.keys()).filter(|k| !known(k)).collect();
    for key in unknown {
        let kind = match (old.get(key), new.get(key)) {
            (a, b) if a == b => continue,
            (None, _) => ChangeKind::Added,
            (_, None) => ChangeKind::Removed,
            _ => ChangeKind::Changed,
        };
        changes.push(Change {
            section: "extra",
            element: key.clone(),
            kind,
            level: Level::Major,
            fields: vec![],
            alias_removed: false,
        });
    }
    sorted(changes)
}

/// The changes in report order (the scalars, the sections, then unknown keys; by element within
/// each), and the largest level among them.
fn sorted(mut changes: Vec<Change>) -> Evolution {
    let rank = |c: &Change| {
        let scalar = SCALARS.iter().position(|(k, _)| *k == c.section);
        let section = SECTIONS.iter().position(|(k, _)| *k == c.section);
        scalar.unwrap_or_else(|| section.map_or(usize::MAX, |i| SCALARS.len() + i))
    };
    changes.sort_by(|a, b| (rank(a), &a.element).cmp(&(rank(b), &b.element)));
    let level = changes.iter().map(|c| c.level).max();
    Evolution { changes, level }
}

/// The elements of one section by identity. A repeated identity gets its occurrence number, so no
/// element is lost.
fn elements(m: &PropertyMap, section: &str, id_keys: &[&str]) -> BTreeMap<String, PropertyMap> {
    let mut out = BTreeMap::new();
    let Some(Value::List(items)) = m.get(section) else {
        return out;
    };
    for item in items {
        let Value::Map(fields) = item else { continue };
        if section == "crosswalks" {
            // the unordered pair is the element's identity: both endpoints, sorted
            let ep = |k: &str| -> String {
                match fields.get(k) {
                    Some(Value::Map(e)) => {
                        let t = |kk: &str| {
                            e.get(kk).and_then(|v| match v {
                                Value::Text(s) => Some(s.clone()),
                                _ => None,
                            })
                        };
                        format!(
                            "{}:{}:{}",
                            t("source").unwrap_or_default(),
                            t("container").unwrap_or_default(),
                            t("field").unwrap_or_default()
                        )
                    }
                    _ => String::new(),
                }
            };
            let (a, b) = (ep("a"), ep("b"));
            let id = if a <= b {
                format!("{a} <> {b}")
            } else {
                format!("{b} <> {a}")
            };
            out.insert(id, fields.clone());
            continue;
        }
        let parts: Vec<&str> = id_keys
            .iter()
            .filter_map(|k| match fields.get(*k) {
                Some(Value::Text(t)) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let base = match id_keys {
            ["name", "domain"] => parts.join(" on "),
            _ => parts.join(" as "),
        };
        let mut id = base.clone();
        let mut n = 1;
        while out.contains_key(&id) {
            n += 1;
            id = format!("{base} #{n}");
        }
        out.insert(id, fields.clone());
    }
    out
}

/// One element of an ontology's property map, by its section and identity as the impact report
/// names them; `None` for an unknown section or an absent element.
pub(crate) fn element(m: &PropertyMap, section: &str, id: &str) -> Option<PropertyMap> {
    section_elements(m, section)?.remove(id)
}

/// Every element of one section, by identity; `None` for an unknown section.
pub(crate) fn section_elements(
    m: &PropertyMap,
    section: &str,
) -> Option<BTreeMap<String, PropertyMap>> {
    let (_, id_keys) = SECTIONS.iter().find(|(s, _)| *s == section)?;
    Some(elements(m, section, id_keys))
}

/// Whether `fields` is a term meaning a class, whose label names that class in queries.
fn names_a_class(section: &str, fields: &PropertyMap) -> bool {
    section == "terms"
        && matches!(fields.get("refers_to"), Some(Value::Map(r))
            if r.get("kind") == Some(&Value::Text("class".into())))
}

fn has_aliases(fields: &PropertyMap) -> bool {
    matches!(fields.get("aliases"), Some(Value::List(l)) if !l.is_empty())
}

/// A changed element: the level of each differing field, and the largest of them.
fn changed(section: &'static str, id: &str, was: &PropertyMap, now: &PropertyMap) -> Change {
    let keys: BTreeSet<&String> = was.keys().chain(now.keys()).collect();
    let mut fields = Vec::new();
    let mut level = Level::None;
    let mut alias_removed = false;
    for key in keys {
        let (a, b) = (was.get(key), now.get(key));
        if a == b {
            continue;
        }
        let k = key.as_str();
        let l = if k == "label" && names_a_class(section, was) {
            // a class term's label names its class in queries: the old label stops resolving
            alias_removed = true;
            Level::Major
        } else if DOC_FIELDS.contains(&k) || (k == "name" && NAMED_BY_ID.contains(&section)) {
            Level::Patch
        } else if k == "status" {
            match b {
                Some(Value::Text(t)) if t == "deprecated" => Level::Minor,
                _ => Level::Patch,
            }
        } else if section == "property_defs" && k == "required" {
            // a property that stops being required is still there for every old reader
            match b {
                Some(Value::Bool(false)) | None => Level::Minor,
                _ => Level::Major,
            }
        } else if ADDITIVE_LISTS.contains(&(section, k)) {
            if grows(a, b) {
                Level::Minor
            } else {
                alias_removed |= k == "aliases";
                Level::Major
            }
        } else {
            Level::Major
        };
        level = level.max(l);
        fields.push(key.clone());
    }
    Change {
        section,
        element: id.to_string(),
        kind: ChangeKind::Changed,
        level,
        fields,
        alias_removed,
    }
}

/// Whether list `b` keeps every item of list `a`.
fn grows(a: Option<&Value>, b: Option<&Value>) -> bool {
    let items = |v: Option<&Value>| match v {
        Some(Value::List(l)) => Some(l.clone()),
        None => Some(vec![]),
        _ => None,
    };
    match (items(a), items(b)) {
        (Some(a), Some(b)) => a.iter().all(|x| b.contains(x)),
        _ => false,
    }
}

impl Evolution {
    /// The compatibility diagnostics of this change: one for a major change, and one for each
    /// element whose alias went away.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        if self.level == Some(Level::Major) {
            out.extend(Diagnostic::new("ONT-COMPAT-001", None, "semantic_version"));
        }
        for c in self.changes.iter().filter(|c| c.alias_removed) {
            out.extend(Diagnostic::new("ONT-COMPAT-002", None, c.section));
        }
        out
    }
}

/// A `MAJOR.MINOR.PATCH` version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemanticVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemanticVersion {
    /// The version of a first publication.
    pub const FIRST: SemanticVersion = SemanticVersion {
        major: 1,
        minor: 0,
        patch: 0,
    };

    /// Exactly three decimal parts without signs, spaces or leading zeros.
    pub fn parse(s: &str) -> Option<SemanticVersion> {
        let part = |p: &str| {
            let digits = !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
            (digits && (p == "0" || !p.starts_with('0')))
                .then(|| p.parse::<u64>().ok())
                .flatten()
        };
        let mut it = s.split('.');
        let v = SemanticVersion {
            major: part(it.next()?)?,
            minor: part(it.next()?)?,
            patch: part(it.next()?)?,
        };
        it.next().is_none().then_some(v)
    }

    /// The version after a change of `level`; `None` if a part would overflow.
    pub fn next(self, level: Level) -> Option<SemanticVersion> {
        let v = self;
        Some(match level {
            Level::None => v,
            Level::Patch => SemanticVersion {
                patch: v.patch.checked_add(1)?,
                ..v
            },
            Level::Minor => SemanticVersion {
                minor: v.minor.checked_add(1)?,
                patch: 0,
                ..v
            },
            Level::Major => SemanticVersion {
                major: v.major.checked_add(1)?,
                minor: 0,
                patch: 0,
            },
        })
    }
}

impl fmt::Display for SemanticVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}
