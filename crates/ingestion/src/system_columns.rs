//! The business view of a source schema: what ontology discovery may propose (AIKOQL-005).
//!
//! The rule itself is the kernel's (`knowledge::system_columns`): a physical name starting with
//! ASCII `_` is a system / ingestion column, MongoDB's `_id` excepted. Here it is applied to
//! source schemas, with the columns the operator re-admitted. Every generator that reads a
//! [`SourceInput`] (drafts, identity / link / merge suggestions, terms, model columns) works on
//! this view, so it behaves exactly as if the reserved columns were absent. The stored snapshot
//! keeps them: it records the source as it is, and its fingerprint does not move.

use crate::{ConnectorMetadata, SourceInput};
pub use aikoql_kernel::knowledge::system_columns::{
    reserved, ExcludedColumn, Exclusion, RESERVED_PREFIX,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// `meta` of the `kind` source `source` as discovery may see it: its reserved columns gone,
/// with every unique group, index and reference that names one (a key with a loader's column in
/// it is no business key). `admit` re-admits by container and exact name. Borrowed when nothing
/// is reserved. Also the columns left out, ordered by container and name.
pub fn business_schema<'m>(
    source: &str,
    kind: &str,
    meta: &'m ConnectorMetadata,
    admit: &BTreeMap<String, Vec<String>>,
) -> (Cow<'m, ConnectorMetadata>, Vec<ExcludedColumn>) {
    let mut gone: BTreeMap<&str, BTreeMap<&str, Exclusion>> = BTreeMap::new();
    for c in &meta.containers {
        let admitted = |f: &str| {
            admit
                .get(&c.name)
                .is_some_and(|cols| cols.iter().any(|x| x == f))
        };
        for f in &c.fields {
            if let Some(why) = reserved(&f.name, kind).filter(|_| !admitted(&f.name)) {
                gone.entry(&c.name).or_default().insert(&f.name, why);
            }
        }
    }
    if gone.is_empty() {
        return (Cow::Borrowed(meta), Vec::new());
    }
    let excluded = gone
        .iter()
        .flat_map(|(c, fields)| {
            fields.iter().map(|(f, why)| ExcludedColumn {
                source: source.to_string(),
                container: c.to_string(),
                field: f.to_string(),
                reason: *why,
            })
        })
        .collect();
    let is_gone = |c: &str, f: &str| gone.get(c).is_some_and(|g| g.contains_key(f));
    let hit = |c: &str, cols: &[String]| cols.iter().any(|f| is_gone(c, f));
    let mut out = meta.clone();
    for c in &mut out.containers {
        let n = c.name.clone();
        // a declared key that held a loader column is no business key, never the rest of it
        let key_cut = c
            .fields
            .iter()
            .any(|f| f.is_primary_key && is_gone(&n, &f.name));
        c.fields.retain(|f| !is_gone(&n, &f.name));
        if key_cut {
            c.fields.iter_mut().for_each(|f| f.is_primary_key = false);
        }
        c.unique_groups.retain(|g| !hit(&n, g));
        c.indexes.retain(|i| !hit(&n, &i.columns));
        if let Some(p) = &mut c.profile {
            p.unprofiled.retain(|f, _| !is_gone(&n, f));
            p.pii.retain(|f, _| !is_gone(&n, f));
        }
    }
    out.references
        .retain(|r| !hit(&r.from_container, &r.from_fields) && !hit(&r.to_container, &r.to_fields));
    (Cow::Owned(out), excluded)
}

/// The columns discovery leaves out of `sources`, with the reason, ordered.
pub fn excluded_columns(sources: &[SourceInput]) -> Vec<ExcludedColumn> {
    Business::of(sources).excluded
}

/// The business view of a set of sources, for the generators to read.
pub(crate) struct Business<'a> {
    metas: Vec<Cow<'a, ConnectorMetadata>>,
    pub(crate) excluded: Vec<ExcludedColumn>,
    /// `(source, container)` whose declared primary key held a left-out column: no key at all,
    /// so no generator proposes the rest of it (or a guess from names) as the identity.
    pub(crate) key_cut: BTreeSet<(String, String)>,
}

impl<'a> Business<'a> {
    pub(crate) fn of(sources: &[SourceInput<'a>]) -> Self {
        let mut excluded = BTreeSet::new();
        let mut key_cut = BTreeSet::new();
        let metas = sources
            .iter()
            .map(|s| {
                let (m, gone) = business_schema(s.name, s.kind, s.meta, s.admit);
                for c in &s.meta.containers {
                    let cut = c.fields.iter().any(|f| {
                        f.is_primary_key
                            && gone
                                .iter()
                                .any(|g| g.container == c.name && g.field == f.name)
                    });
                    if cut {
                        key_cut.insert((s.name.to_string(), c.name.clone()));
                    }
                }
                excluded.extend(gone);
                m
            })
            .collect();
        Business {
            metas,
            excluded: excluded.into_iter().collect(),
            key_cut,
        }
    }

    /// `sources` again, each reading its business view.
    pub(crate) fn inputs<'b>(&'b self, sources: &[SourceInput<'b>]) -> Vec<SourceInput<'b>> {
        sources
            .iter()
            .zip(&self.metas)
            .map(|(s, m)| SourceInput {
                name: s.name,
                kind: s.kind,
                meta: m,
                admit: s.admit,
            })
            .collect()
    }
}
