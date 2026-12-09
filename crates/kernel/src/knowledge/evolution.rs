//! How one ontology version differs from the one before it, and what that means for its readers.
//!
//! [`classify`] compares two definitions element by element and grades each change as patch (a
//! documentation or metadata correction), minor (something added) or major (something removed or
//! changed in meaning). The grade is computed, never taken from a caller, and it fails closed: a
//! change this server cannot judge, such as one to a key it does not know, is major.
//!
//! A change names its section, its element and the fields that changed, never a stored value, so a
//! report can be shown to any reader of the ontology.

use super::diagnostics::Diagnostic;
use super::ontology::OntologyDef;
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
pub fn classify(old: &OntologyDef, new: &OntologyDef) -> Evolution {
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
                    alias_removed: has_aliases(was),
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
    // report order: the scalars, the sections, then unknown keys; by element within each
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
        let l = if DOC_FIELDS.contains(&k) || (k == "name" && NAMED_BY_ID.contains(&section)) {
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
