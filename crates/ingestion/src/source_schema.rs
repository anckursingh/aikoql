//! Source-schema identity: a stable fingerprint of a `ConnectorMetadata` and a
//! structural diff between two snapshots of the same source.

use crate::connector_bridge::{ConnectorMetadata, ContainerInfo};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ContainerDiff {
    pub name: String,
    pub added_fields: Vec<String>,
    pub removed_fields: Vec<String>,
    /// (field, old type, new type)
    pub type_changes: Vec<(String, String, String)>,
    #[serde(default)]
    pub added_indexes: Vec<String>,
    #[serde(default)]
    pub removed_indexes: Vec<String>,
    /// Same index name, different columns / uniqueness / method.
    #[serde(default)]
    pub redefined_indexes: Vec<String>,
    #[serde(default)]
    pub added_checks: Vec<String>,
    #[serde(default)]
    pub removed_checks: Vec<String>,
    #[serde(default)]
    pub redefined_checks: Vec<String>,
    /// (property, old value, new value); an absent side is the empty string.
    #[serde(default)]
    pub property_changes: Vec<(String, String, String)>,
    /// The indexes became unknown or known again: (old reason, new reason), an empty side known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexes_unknown: Option<(String, String)>,
    /// The field list became cut or whole: (old, new).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields_truncated: Option<(bool, bool)>,
    /// (field, attribute, old, new) for a field kept under its name whose key, nullability,
    /// uniqueness, provenance or observed types changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_changes: Vec<(String, String, String, String)>,
    /// (what, old, new) for the container's unique groups or kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata_changes: Vec<(String, String, String)>,
}

impl ContainerDiff {
    fn is_empty(&self) -> bool {
        self.added_fields.is_empty()
            && self.removed_fields.is_empty()
            && self.type_changes.is_empty()
            && self.added_indexes.is_empty()
            && self.removed_indexes.is_empty()
            && self.redefined_indexes.is_empty()
            && self.added_checks.is_empty()
            && self.removed_checks.is_empty()
            && self.redefined_checks.is_empty()
            && self.property_changes.is_empty()
            && self.indexes_unknown.is_none()
            && self.fields_truncated.is_none()
            && self.field_changes.is_empty()
            && self.metadata_changes.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SchemaDiff {
    pub added_containers: Vec<String>,
    pub removed_containers: Vec<String>,
    pub changed: Vec<ContainerDiff>,
    /// References as `from(fields) -> to(fields) name`; a redefined one is removed and added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_references: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_references: Vec<String>,
    /// (what, old, new) for the source as a whole: its kind or its container list being cut.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata_changes: Vec<(String, String, String)>,
}

impl SchemaDiff {
    pub fn is_empty(&self) -> bool {
        self.added_containers.is_empty()
            && self.removed_containers.is_empty()
            && self.changed.is_empty()
            && self.added_references.is_empty()
            && self.removed_references.is_empty()
            && self.metadata_changes.is_empty()
    }
}

impl ConnectorMetadata {
    /// SHA-256 hex of the schema's identity: names, types, keys, nullability,
    /// references and observed type sets; never row counts, sample sizes or ratios.
    pub fn fingerprint(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for c in &self.containers {
            let mut uniques: Vec<String> = c
                .unique_groups
                .iter()
                .map(|g| {
                    let mut g = g.clone();
                    g.sort();
                    g.join(",")
                })
                .collect();
            uniques.sort();
            lines.push(format!(
                "C|{}|{}|{}",
                c.schema.as_deref().unwrap_or(""),
                c.name,
                uniques.join(";")
            ));
            // present only when non-empty, so a schema without them keeps the
            // fingerprint it had before this metadata existed
            for i in &c.indexes {
                lines.push(format!(
                    "I|{}|{}|{}|{}|{}|{}",
                    c.name,
                    i.name,
                    i.columns.join(","),
                    i.unique,
                    i.method.as_deref().unwrap_or(""),
                    i.predicate.as_deref().unwrap_or("")
                ));
            }
            if c.fields_truncated {
                lines.push(format!("X|{}|fields", c.name));
            }
            if let Some(why) = &c.indexes_unknown {
                lines.push(format!("U|{}|indexes|{why}", c.name));
            }
            for k in &c.checks {
                lines.push(format!("K|{}|{}|{}", c.name, k.name, k.expression));
            }
            if let Some(kind) = &c.kind {
                lines.push(format!("T|{}|{kind}", c.name));
            }
            for (key, value) in &c.properties {
                lines.push(format!("P|{}|{key}|{value}", c.name));
            }
            for f in &c.fields {
                let mut observed = f
                    .profile
                    .as_ref()
                    .map(|p| p.types.clone())
                    .unwrap_or_default();
                observed.sort();
                lines.push(format!(
                    "F|{}|{}|{}|{}|{}|{}|{:?}|{}",
                    c.name,
                    f.name,
                    f.data_type,
                    f.is_primary_key,
                    f.nullable,
                    f.is_unique,
                    f.provenance,
                    observed.join(",")
                ));
            }
        }
        for r in &self.references {
            lines.push(format!(
                "R|{}|{}|{}|{}|{}",
                r.from_container,
                r.from_fields.join(","),
                r.to_container,
                r.to_fields.join(","),
                r.name.as_deref().unwrap_or("")
            ));
        }
        lines.sort();
        let mut h = Sha256::new();
        h.update(self.connector_type.as_bytes());
        h.update([u8::from(self.truncated)]);
        for l in &lines {
            h.update(l.as_bytes());
            h.update(b"\n");
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Added, removed and redefined (same name, different definition) items of a
/// named list, each sorted by name.
fn named_diff<T: PartialEq>(
    old: &[T],
    new: &[T],
    key: impl for<'a> Fn(&'a T) -> (&'a String, &'a T),
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let o: BTreeMap<&String, &T> = old.iter().map(&key).collect();
    let n: BTreeMap<&String, &T> = new.iter().map(&key).collect();
    let pick = |from: &BTreeMap<&String, &T>, other: &BTreeMap<&String, &T>| -> Vec<String> {
        from.keys()
            .filter(|k| !other.contains_key(*k))
            .map(|k| (*k).clone())
            .collect()
    };
    let redefined = n
        .iter()
        .filter(|(k, v)| o.get(*k).is_some_and(|ov| ov != *v))
        .map(|(k, _)| (*k).clone())
        .collect();
    (pick(&n, &o), pick(&o, &n), redefined)
}

/// What changed between two snapshots of one source, by container and field name.
pub fn diff_metadata(old: &ConnectorMetadata, new: &ConnectorMetadata) -> SchemaDiff {
    let names = |m: &ConnectorMetadata| -> BTreeSet<String> {
        m.containers.iter().map(|c| c.name.clone()).collect()
    };
    let (o, n) = (names(old), names(new));
    let reference = |r: &crate::connector_bridge::ReferenceInfo| {
        format!(
            "{}({}) -> {}({}) {}",
            r.from_container,
            r.from_fields.join(","),
            r.to_container,
            r.to_fields.join(","),
            r.name.as_deref().unwrap_or("")
        )
    };
    let (or, nr): (BTreeSet<String>, BTreeSet<String>) = (
        old.references.iter().map(reference).collect(),
        new.references.iter().map(reference).collect(),
    );
    let mut metadata_changes = Vec::new();
    for (what, o, n) in [
        (
            "kind",
            old.connector_type.clone(),
            new.connector_type.clone(),
        ),
        (
            "containers cut",
            old.truncated.to_string(),
            new.truncated.to_string(),
        ),
    ] {
        if o != n {
            metadata_changes.push((what.to_string(), o, n));
        }
    }
    let mut diff = SchemaDiff {
        added_containers: n.difference(&o).cloned().collect(),
        removed_containers: o.difference(&n).cloned().collect(),
        changed: Vec::new(),
        added_references: nr.difference(&or).cloned().collect(),
        removed_references: or.difference(&nr).cloned().collect(),
        metadata_changes,
    };
    for nc in &new.containers {
        let Some(oc) = old.containers.iter().find(|c| c.name == nc.name) else {
            continue;
        };
        let types = |c: &ContainerInfo| -> BTreeMap<String, String> {
            c.fields
                .iter()
                .map(|f| (f.name.clone(), f.data_type.clone()))
                .collect()
        };
        let (ot, nt) = (types(oc), types(nc));
        // a cut list knows its fields only up to the last name it kept; past that, absent is unknown. The
        // key is kept whatever its name, so it is not the boundary
        let known = |c: &ContainerInfo, name: &str| {
            !c.fields_truncated
                || c.fields
                    .iter()
                    .any(|f| !f.is_primary_key && f.name.as_str() >= name)
        };
        // indexes nobody could read did not appear or vanish: only their being unknown changed
        let unknown = oc.indexes_unknown.is_some() || nc.indexes_unknown.is_some();
        let (added_indexes, removed_indexes, redefined_indexes) = if unknown {
            Default::default()
        } else {
            named_diff(&oc.indexes, &nc.indexes, |i| (&i.name, i))
        };
        let indexes_unknown = (oc.indexes_unknown != nc.indexes_unknown).then(|| {
            (
                oc.indexes_unknown.clone().unwrap_or_default(),
                nc.indexes_unknown.clone().unwrap_or_default(),
            )
        });
        let (added_checks, removed_checks, redefined_checks) =
            named_diff(&oc.checks, &nc.checks, |k| (&k.name, k));
        let property_changes = oc
            .properties
            .keys()
            .chain(nc.properties.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|k| {
                let (o, n) = (oc.properties.get(k), nc.properties.get(k));
                (o != n).then(|| {
                    (
                        k.clone(),
                        o.cloned().unwrap_or_default(),
                        n.cloned().unwrap_or_default(),
                    )
                })
            })
            .collect();
        let mut field_changes = Vec::new();
        for nf in &nc.fields {
            let Some(of) = oc.fields.iter().find(|f| f.name == nf.name) else {
                continue;
            };
            let observed = |f: &crate::connector_bridge::FieldInfo| {
                let mut t = f
                    .profile
                    .as_ref()
                    .map(|p| p.types.clone())
                    .unwrap_or_default();
                t.sort();
                t.join(",")
            };
            for (what, o, n) in [
                (
                    "primary key",
                    of.is_primary_key.to_string(),
                    nf.is_primary_key.to_string(),
                ),
                ("nullable", of.nullable.to_string(), nf.nullable.to_string()),
                ("unique", of.is_unique.to_string(), nf.is_unique.to_string()),
                (
                    "provenance",
                    format!("{:?}", of.provenance),
                    format!("{:?}", nf.provenance),
                ),
                ("observed types", observed(of), observed(nf)),
            ] {
                if o != n {
                    field_changes.push((nf.name.clone(), what.to_string(), o, n));
                }
            }
        }
        let groups = |c: &ContainerInfo| {
            let mut g: Vec<String> = c
                .unique_groups
                .iter()
                .map(|g| {
                    let mut g = g.clone();
                    g.sort();
                    g.join(",")
                })
                .collect();
            g.sort();
            g.join(";")
        };
        let mut metadata_changes = Vec::new();
        for (what, o, n) in [
            ("unique groups", groups(oc), groups(nc)),
            (
                "kind",
                oc.kind.clone().unwrap_or_default(),
                nc.kind.clone().unwrap_or_default(),
            ),
        ] {
            if o != n {
                metadata_changes.push((what.to_string(), o, n));
            }
        }
        let cd = ContainerDiff {
            field_changes,
            metadata_changes,
            added_indexes,
            removed_indexes,
            redefined_indexes,
            added_checks,
            removed_checks,
            redefined_checks,
            property_changes,
            indexes_unknown,
            fields_truncated: (oc.fields_truncated != nc.fields_truncated)
                .then_some((oc.fields_truncated, nc.fields_truncated)),
            name: nc.name.clone(),
            added_fields: nt
                .keys()
                .filter(|k| !ot.contains_key(*k) && known(oc, k))
                .cloned()
                .collect(),
            removed_fields: ot
                .keys()
                .filter(|k| !nt.contains_key(*k) && known(nc, k))
                .cloned()
                .collect(),
            type_changes: nt
                .iter()
                .filter_map(|(k, v)| match ot.get(k) {
                    Some(old_t) if old_t != v => Some((k.clone(), old_t.clone(), v.clone())),
                    _ => None,
                })
                .collect(),
        };
        if !cd.is_empty() {
            diff.changed.push(cd);
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector_bridge::{
        CheckInfo, ContainerInfo, FieldInfo, FieldProfile, IndexInfo, Provenance, ReferenceInfo,
    };

    fn field(name: &str, ty: &str) -> FieldInfo {
        FieldInfo {
            name: name.into(),
            data_type: ty.into(),
            nullable: false,
            ..Default::default()
        }
    }

    fn meta() -> ConnectorMetadata {
        ConnectorMetadata {
            connector_type: "postgres".into(),
            label: "shop".into(),
            containers: vec![
                ContainerInfo {
                    name: "customers".into(),
                    fields: vec![field("id", "int"), field("email", "text")],
                    row_count: Some(10),
                    ..Default::default()
                },
                ContainerInfo {
                    name: "orders".into(),
                    fields: vec![field("id", "int"), field("customer_id", "int")],
                    row_count: Some(99),
                    ..Default::default()
                },
            ],
            references: vec![ReferenceInfo {
                from_container: "orders".into(),
                from_fields: vec!["customer_id".into()],
                to_container: "customers".into(),
                to_fields: vec!["id".into()],
                name: Some("orders_customer_fk".into()),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_schema_without_indexes_checks_or_kinds_keeps_its_pre_existing_fingerprint() {
        // stored snapshots must not all "change" the day this metadata was added
        assert_eq!(
            meta().fingerprint(),
            "3e6cd8bb904df197be7502db49c1b476a73791e8923ac7c284ef853279129ed1"
        );
    }

    fn with(f: impl FnOnce(&mut ContainerInfo)) -> ConnectorMetadata {
        let mut m = meta();
        f(&mut m.containers[1]);
        m
    }

    fn idx(name: &str, cols: &[&str], unique: bool) -> IndexInfo {
        IndexInfo {
            name: name.into(),
            columns: cols.iter().map(|c| c.to_string()).collect(),
            unique,
            method: Some("btree".into()),
            predicate: None,
        }
    }

    #[test]
    fn indexes_checks_kind_and_properties_are_part_of_the_schema_identity() {
        let base = meta().fingerprint();
        let indexed = with(|c| {
            c.indexes
                .push(idx("orders_customer_idx", &["customer_id"], false))
        });
        assert_ne!(indexed.fingerprint(), base);
        let unique = with(|c| {
            c.indexes
                .push(idx("orders_customer_idx", &["customer_id"], true))
        });
        assert_ne!(unique.fingerprint(), indexed.fingerprint(), "unique vs not");
        let reordered = with(|c| {
            c.indexes.push(idx("b", &["x", "y"], false));
            c.indexes.push(idx("a", &["customer_id"], false));
        });
        let swapped = with(|c| {
            c.indexes.push(idx("a", &["customer_id"], false));
            c.indexes.push(idx("b", &["x", "y"], false));
        });
        assert_eq!(
            reordered.fingerprint(),
            swapped.fingerprint(),
            "index order is not identity"
        );
        let cols_swapped = with(|c| c.indexes.push(idx("b", &["y", "x"], false)));
        let cols = with(|c| c.indexes.push(idx("b", &["x", "y"], false)));
        assert_ne!(
            cols.fingerprint(),
            cols_swapped.fingerprint(),
            "column order IS identity"
        );
        let check = with(|c| {
            c.checks.push(CheckInfo {
                name: "pos".into(),
                expression: "total > 0".into(),
            })
        });
        let check2 = with(|c| {
            c.checks.push(CheckInfo {
                name: "pos".into(),
                expression: "total >= 0".into(),
            })
        });
        assert_ne!(check.fingerprint(), base);
        assert_ne!(check.fingerprint(), check2.fingerprint());
        let view = with(|c| c.kind = Some("materialized_view".into()));
        assert_ne!(view.fingerprint(), base);
        let engine = with(|c| {
            c.properties.insert("engine".into(), "MergeTree".into());
        });
        let engine2 = with(|c| {
            c.properties
                .insert("engine".into(), "ReplacingMergeTree".into());
        });
        assert_ne!(engine.fingerprint(), base);
        assert_ne!(engine.fingerprint(), engine2.fingerprint());
    }

    #[test]
    fn indexes_the_source_would_not_show_are_unknown_not_none() {
        let none = meta();
        let unknown = with(|c| c.indexes_unknown = Some("not permitted".into()));
        // "unknown" is its own identity; "none" keeps the fingerprint it always had
        assert_ne!(unknown.fingerprint(), none.fingerprint());
        assert_eq!(
            none.fingerprint(),
            "3e6cd8bb904df197be7502db49c1b476a73791e8923ac7c284ef853279129ed1"
        );
        // losing sight of known indexes is reported as that, never as the indexes being dropped
        let known = with(|c| {
            c.indexes
                .push(idx("orders_customer_idx", &["customer_id"], false))
        });
        let d = diff_metadata(&known, &unknown);
        assert_eq!(d.changed.len(), 1, "{d:?}");
        let c = &d.changed[0];
        assert!(
            c.removed_indexes.is_empty() && c.added_indexes.is_empty(),
            "{c:?}"
        );
        assert_eq!(
            c.indexes_unknown,
            Some((String::new(), "not permitted".into()))
        );
        let back = diff_metadata(&unknown, &known);
        assert!(back.changed[0].added_indexes.is_empty());
        assert_eq!(
            back.changed[0].indexes_unknown,
            Some(("not permitted".into(), String::new()))
        );
        assert!(diff_metadata(&unknown, &unknown).is_empty());
        // and it survives a round trip through the stored JSON; absent when known
        let j = serde_json::to_value(&unknown).unwrap();
        assert_eq!(j["containers"][1]["indexes_unknown"], "not permitted");
        assert!(serde_json::to_value(&none).unwrap()["containers"][1]
            .get("indexes_unknown")
            .is_none());
        let back: ConnectorMetadata = serde_json::from_value(j).unwrap();
        assert_eq!(back.fingerprint(), unknown.fingerprint());
    }

    #[test]
    fn a_cut_field_list_is_its_own_identity_and_its_tail_is_not_reported_removed() {
        // orders holds customer_id < id < note < total; the cut keeps the first two by name
        let whole = with(|c| {
            c.fields.push(field("note", "text"));
            c.fields.push(field("total", "int"));
        });
        let cut = with(|c| c.fields_truncated = true);
        assert_ne!(cut.fingerprint(), meta().fingerprint());
        let d = diff_metadata(&whole, &cut);
        assert_eq!(d.changed.len(), 1, "{d:?}");
        let c = &d.changed[0];
        assert!(c.removed_fields.is_empty(), "{c:?}");
        assert_eq!(c.fields_truncated, Some((false, true)));
        // and the other way: fields past the old cut were never known missing, so they did not appear
        let back = diff_metadata(&cut, &whole);
        assert!(back.changed[0].added_fields.is_empty(), "{back:?}");
        // a field before the cut is still a real change
        let early = with(|c| {
            c.fields_truncated = true;
            c.fields.retain(|f| f.name != "customer_id");
            c.fields.push(field("amount", "int"));
        });
        let d = diff_metadata(&cut, &early);
        assert_eq!(d.changed[0].removed_fields, ["customer_id"]);
        assert_eq!(d.changed[0].added_fields, ["amount"]);
        // the pinned key is not the boundary: "_id" sorts after capitals, which a cut tail may hold
        let key = |name: &str| FieldInfo {
            is_primary_key: true,
            ..field(name, "ObjectId")
        };
        let pascal = |cut: bool, names: &[&str]| {
            with(|c| {
                c.fields = vec![key("_id")];
                c.fields.extend(names.iter().map(|n| field(n, "String")));
                c.fields_truncated = cut;
            })
        };
        let d = diff_metadata(&pascal(false, &["Apple", "Zip"]), &pascal(true, &["Apple"]));
        assert!(d.changed[0].removed_fields.is_empty(), "{d:?}");
        let d = diff_metadata(&pascal(true, &["Apple"]), &pascal(false, &["Apple", "Zip"]));
        assert!(d.changed[0].added_fields.is_empty(), "{d:?}");
        assert!(serde_json::to_value(meta()).unwrap()["containers"][1]
            .get("fields_truncated")
            .is_none());
    }

    #[test]
    fn the_diff_names_added_and_removed_indexes_and_checks_and_changed_properties() {
        let old = with(|c| {
            c.indexes.push(idx("keep", &["a"], false));
            c.indexes.push(idx("gone", &["b"], false));
            c.checks.push(CheckInfo {
                name: "old_chk".into(),
                expression: "a > 0".into(),
            });
            c.properties.insert("engine".into(), "MergeTree".into());
        });
        let new = with(|c| {
            c.indexes.push(idx("keep", &["a"], false));
            c.indexes.push(idx("fresh", &["c"], true));
            c.checks.push(CheckInfo {
                name: "new_chk".into(),
                expression: "a > 1".into(),
            });
            c.properties
                .insert("engine".into(), "ReplacingMergeTree".into());
        });
        let d = diff_metadata(&old, &new);
        assert_eq!(d.changed.len(), 1, "{d:?}");
        let c = &d.changed[0];
        assert_eq!(
            (c.added_indexes.clone(), c.removed_indexes.clone()),
            (vec!["fresh".to_string()], vec!["gone".to_string()])
        );
        assert_eq!(
            (c.added_checks.clone(), c.removed_checks.clone()),
            (vec!["new_chk".to_string()], vec!["old_chk".to_string()])
        );
        assert_eq!(
            c.property_changes,
            [(
                "engine".to_string(),
                "MergeTree".to_string(),
                "ReplacingMergeTree".to_string()
            )]
        );
        assert!(c.added_fields.is_empty() && c.removed_fields.is_empty());
        // an index definition change under the same name is a change too
        let redef = with(|c| c.indexes.push(idx("keep", &["z"], false)));
        let base = with(|c| c.indexes.push(idx("keep", &["a"], false)));
        let d = diff_metadata(&base, &redef);
        assert_eq!(d.changed[0].redefined_indexes, ["keep"], "{d:?}");
    }

    #[test]
    fn old_json_without_the_new_keys_still_deserialises() {
        let j = r#"{"connector_type":"postgres","label":"x","containers":[{"name":"t","fields":[{"name":"id","data_type":"int","is_primary_key":true,"nullable":false,"is_unique":true}],"row_count":null}],"references":[],"version":null}"#;
        let m: ConnectorMetadata = serde_json::from_str(j).unwrap();
        assert_eq!(m.containers[0].fields[0].provenance, Provenance::Declared);
        assert!(m.containers[0].unique_groups.is_empty() && !m.truncated);
    }

    #[test]
    fn fingerprint_is_sha256_hex_and_ignores_row_counts_and_order() {
        let a = meta();
        let mut b = meta();
        b.containers.reverse();
        b.containers[0].fields.reverse();
        b.containers[0].row_count = Some(123_456);
        assert_eq!(a.fingerprint().len(), 64);
        assert!(a.fingerprint().chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn fingerprint_changes_on_new_column_type_change_or_nullability() {
        let base = meta().fingerprint();
        let mut added = meta();
        added.containers[0].fields.push(field("phone", "text"));
        let mut retyped = meta();
        retyped.containers[0].fields[1].data_type = "varchar".into();
        let mut nullable = meta();
        nullable.containers[0].fields[1].nullable = true;
        for (what, m) in [
            ("added", added),
            ("retyped", retyped),
            ("nullable", nullable),
        ] {
            assert_ne!(m.fingerprint(), base, "{what}");
        }
    }

    #[test]
    fn observed_ratios_do_not_change_the_fingerprint_but_observed_types_do() {
        let profile = |types: &[&str], presence: f64| FieldProfile {
            types: types.iter().map(|t| t.to_string()).collect(),
            presence_ratio: Some(presence),
            null_ratio: Some(0.0),
            samples: 100,
            ..Default::default()
        };
        let with = |p: FieldProfile| {
            let mut m = meta();
            m.containers[0].fields[1].provenance = Provenance::Observed;
            m.containers[0].fields[1].profile = Some(p);
            m.fingerprint()
        };
        assert_eq!(with(profile(&["Int"], 0.9)), with(profile(&["Int"], 0.4)));
        assert_ne!(
            with(profile(&["Int"], 0.9)),
            with(profile(&["Int", "Null"], 0.9))
        );
    }

    #[test]
    fn diff_reports_added_removed_and_retyped_fields() {
        let old = meta();
        let mut new = meta();
        new.containers[0].fields.push(field("phone", "text"));
        new.containers[0].fields.retain(|f| f.name != "email");
        new.containers[1].fields[1].data_type = "bigint".into();
        new.containers.push(ContainerInfo {
            name: "refunds".into(),
            ..Default::default()
        });
        new.containers.retain(|c| c.name != "nothing");
        let d = diff_metadata(&old, &new);
        assert_eq!(d.added_containers, ["refunds"]);
        assert!(d.removed_containers.is_empty());
        let customers = d.changed.iter().find(|c| c.name == "customers").unwrap();
        assert_eq!(customers.added_fields, ["phone"]);
        assert_eq!(customers.removed_fields, ["email"]);
        let orders = d.changed.iter().find(|c| c.name == "orders").unwrap();
        assert_eq!(
            orders.type_changes,
            [(
                "customer_id".to_string(),
                "int".to_string(),
                "bigint".to_string()
            )]
        );
    }

    #[test]
    fn diff_reports_removed_containers_and_identical_is_empty() {
        let old = meta();
        let mut new = meta();
        assert!(diff_metadata(&old, &new).is_empty());
        new.containers.retain(|c| c.name != "orders");
        assert_eq!(diff_metadata(&old, &new).removed_containers, ["orders"]);
    }

    /// Two same-named tables in different schemas, as discovery names them (`orders` in public,
    /// `archive:orders`): each changes, is added or is removed on its own; a table that moves schema
    /// is one removed and one added; swapping their columns changes the fingerprint.
    fn two_schemas() -> ConnectorMetadata {
        let mut m = meta();
        m.containers.clear();
        m.references.clear();
        for (name, schema, cols) in [
            ("orders", "public", [("id", "int"), ("total", "numeric")]),
            (
                "archive:orders",
                "archive",
                [("ref", "text"), ("closed", "date")],
            ),
        ] {
            m.containers.push(ContainerInfo {
                name: name.into(),
                schema: Some(schema.into()),
                fields: cols.iter().map(|(n, t)| field(n, t)).collect(),
                ..Default::default()
            });
        }
        m
    }

    #[test]
    fn same_named_tables_of_two_schemas_diff_apart() {
        let old = two_schemas();
        let mut new = two_schemas();
        new.containers[1].fields[1].data_type = "timestamp".into();
        let d = diff_metadata(&old, &new);
        assert_eq!(d.changed.len(), 1, "{d:?}");
        assert_eq!(d.changed[0].name, "archive:orders");
        assert_eq!(
            d.changed[0].type_changes,
            [(
                "closed".to_string(),
                "date".to_string(),
                "timestamp".to_string()
            )]
        );
        // the public table moves to the archive schema: one removed, one added
        let mut moved = two_schemas();
        moved.containers.remove(1);
        let mut moved_to = moved.clone();
        moved_to.containers[0].name = "archive:orders".into();
        moved_to.containers[0].schema = Some("archive".into());
        let d = diff_metadata(&moved, &moved_to);
        assert_eq!(
            (d.removed_containers, d.added_containers),
            (
                vec!["orders".to_string()],
                vec!["archive:orders".to_string()]
            )
        );
        // the columns of the two tables swapped: the same multiset of fields, another schema
        let mut swapped = two_schemas();
        let (a, b) = swapped.containers.split_at_mut(1);
        std::mem::swap(&mut a[0].fields, &mut b[0].fields);
        assert_ne!(swapped.fingerprint(), old.fingerprint());
        assert!(!diff_metadata(&old, &swapped).is_empty());
    }

    /// Every change the fingerprint sees is one the diff explains: each case changes one thing a
    /// downstream reader depends on, and both the fingerprint and the diff move.
    #[test]
    fn every_fingerprinted_change_is_in_the_diff() {
        type Change = fn(&mut ConnectorMetadata);
        let cases: Vec<(&str, Change)> = vec![
            ("field added", |m| {
                m.containers[0].fields.push(field("phone", "text"))
            }),
            ("type", |m| {
                m.containers[0].fields[1].data_type = "varchar".into()
            }),
            ("nullability", |m| m.containers[0].fields[1].nullable = true),
            ("primary key", |m| {
                m.containers[0].fields[1].is_primary_key = true
            }),
            ("unique", |m| m.containers[0].fields[1].is_unique = true),
            ("provenance", |m| {
                m.containers[0].fields[1].provenance = Provenance::Observed
            }),
            ("observed types", |m| {
                m.containers[0].fields[1].profile = Some(FieldProfile {
                    types: vec!["string".into(), "int".into()],
                    ..Default::default()
                })
            }),
            ("unique group", |m| {
                m.containers[0].unique_groups = vec![vec!["email".into()]]
            }),
            ("index", |m| {
                m.containers[0].indexes.push(IndexInfo {
                    name: "c_email".into(),
                    columns: vec!["email".into()],
                    ..Default::default()
                })
            }),
            ("check", |m| {
                m.containers[0].checks.push(CheckInfo {
                    name: "c_ok".into(),
                    expression: "id > 0".into(),
                })
            }),
            ("kind", |m| m.containers[0].kind = Some("view".into())),
            ("property", |m| {
                m.containers[0]
                    .properties
                    .insert("engine".into(), "MergeTree".into());
            }),
            ("fields cut", |m| m.containers[0].fields_truncated = true),
            ("indexes unknown", |m| {
                m.containers[0].indexes_unknown = Some("no privilege".into())
            }),
            ("reference removed", |m| m.references.clear()),
            ("reference redefined", |m| {
                m.references[0].to_fields = vec!["email".into()]
            }),
            ("container list cut", |m| m.truncated = true),
        ];
        let base = meta();
        for (what, change) in cases {
            let mut m = meta();
            change(&mut m);
            assert_ne!(m.fingerprint(), base.fingerprint(), "{what}: fingerprint");
            let d = diff_metadata(&base, &m);
            assert!(!d.is_empty(), "{what}: the diff explains nothing");
            let back = diff_metadata(&m, &base);
            assert!(
                !back.is_empty(),
                "{what}: the reverse diff explains nothing"
            );
        }
    }
}
