//! Checks of an ontology against what the server knows about its sources and its caller: every
//! mapped container and column exists in the source's recorded schema (mappings), every link names
//! a target that exists there (relationships), and no metric reads a property hidden from the
//! caller (security). A schema that is not recorded, or was cut short, is a warning: what was not
//! seen is unknown, not absent.

use crate::Kernel;
use aikoql_ingestion::{ConnectorMetadata, ContainerInfo, FieldInfo};
use aikoql_kernel::knowledge::diagnostics::Diagnostic;
use aikoql_kernel::knowledge::ontology::{Cardinality, MappingEntry, PropertyDef};
use aikoql_kernel::{OntologyDef, PropertyMask, Subject};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The source and security diagnostics of `def` in the `tenant` scope, as `subject` sees them.
pub(crate) fn check(
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    def: &OntologyDef,
) -> Result<Vec<Diagnostic>, String> {
    // recorded schemas are admin data, as the source routes are: anyone else sees every
    // source mapping as unchecked, so a present container looks like a missing one
    let schemas = if subject.roles.iter().any(|r| r == "admin") {
        Schemas::load(k, tenant)?
    } else {
        Schemas {
            by_kind: BTreeMap::new(),
            by_source: BTreeMap::new(),
        }
    };
    let mut out = Vec::new();
    let mixed = schemas.mixed_text(def);
    for (i, m) in def.mappings.iter().enumerate() {
        // objects written to this server directly: no source schema describes them
        if m.source == "native" {
            continue;
        }
        for code in schemas.mapping_codes(def, m, &mixed) {
            out.push(diagnostic(code, "mappings").at(i));
        }
    }
    let mut masks: HashMap<String, PropertyMask> = HashMap::new();
    let reading = def
        .metrics_reading(|class, prop| hidden(k, subject, tenant, def, class, prop, &mut masks))?;
    for i in reading {
        out.push(diagnostic("ONT-SEC-002", "metrics").at(i));
    }
    Ok(out)
}

fn diagnostic(code: &str, section: &str) -> Diagnostic {
    Diagnostic::new(code, None, section).expect("a code and section of the table")
}

/// Whether a rule hides `class.prop` from `subject`: on the class, or on the column of any
/// container mapped to the class (imported rows are typed by their container).
fn hidden(
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    def: &OntologyDef,
    class: &str,
    prop: &str,
    masks: &mut HashMap<String, PropertyMask>,
) -> Result<bool, String> {
    let mut hides = |ty: &str, name: &str| -> Result<bool, String> {
        if !masks.contains_key(ty) {
            let mask = k
                .property_mask(subject, tenant, ty)
                .map_err(|e| e.to_string())?;
            masks.insert(ty.to_string(), mask);
        }
        Ok(masks[ty].hides(name))
    };
    if hides(class, prop)? {
        return Ok(true);
    }
    for m in def.mappings.iter().filter(|m| m.class == class) {
        let renamed = m.property_map.iter().filter(|(_, p)| *p == prop);
        let mut columns: Vec<&str> = renamed.map(|(c, _)| c.as_str()).collect();
        // a column the map does not rename passes through under its own name
        if !m.property_map.contains_key(prop) {
            columns.push(prop);
        }
        for c in columns {
            if hides(&m.physical_type, c)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The recorded schemas of the scope's sources, by source kind.
struct Schemas {
    by_kind: BTreeMap<&'static str, Kind>,
    /// Each configured source's own recorded schema, by its name.
    by_source: BTreeMap<String, Kind>,
}

#[derive(Default)]
struct Kind {
    /// Every configured source of the kind has a recorded schema, and none was cut short.
    complete: bool,
    recorded: Vec<ConnectorMetadata>,
}

/// What the recorded schemas say about a container.
enum Seen<'a> {
    Found(Vec<&'a ContainerInfo>),
    Absent,
    Unknown,
}

impl Schemas {
    /// Only the scope's own sources: another tenant's schema must never decide a finding.
    fn load(k: &Kernel, tenant: Option<&str>) -> Result<Self, String> {
        let mut by_kind: BTreeMap<&'static str, Kind> = BTreeMap::new();
        let mut by_source: BTreeMap<String, Kind> = BTreeMap::new();
        for src in super::configured(k, tenant)?
            .iter()
            .filter(|s| s.tenant.as_deref() == tenant)
        {
            let kind = by_kind.entry(src.kind.as_str()).or_insert(Kind {
                complete: true,
                recorded: Vec::new(),
            });
            let mut own = Kind {
                complete: true,
                recorded: Vec::new(),
            };
            match super::store::latest_snapshot(k, src)? {
                Some(meta) => {
                    kind.complete &= !meta.truncated;
                    own.complete = !meta.truncated;
                    kind.recorded.push(meta.clone());
                    own.recorded.push(meta);
                }
                None => {
                    kind.complete = false;
                    own.complete = false;
                }
            }
            by_source.insert(src.name.clone(), own);
        }
        Ok(Schemas { by_kind, by_source })
    }

    /// The container a mapping reads: in the schema of the source it names, its physical type
    /// being `<source>:<container>`; a mapping naming a source kind instead is looked up across
    /// every source of that kind.
    fn container(&self, source: &str, physical: &str) -> Seen<'_> {
        let (k, name) = match self.by_source.get(source) {
            Some(own) => match physical
                .strip_prefix(source)
                .and_then(|r| r.strip_prefix(':'))
            {
                Some(container) => (own, container),
                None => return Seen::Absent,
            },
            None => match self.by_kind.get(source) {
                Some(k) => (k, physical),
                None => return Seen::Unknown,
            },
        };
        let found: Vec<&ContainerInfo> = k
            .recorded
            .iter()
            .flat_map(|m| m.containers.iter().filter(|c| c.name == name))
            .collect();
        match (found.is_empty(), k.complete) {
            (false, _) => Seen::Found(found),
            (true, true) => Seen::Absent,
            (true, false) => Seen::Unknown,
        }
    }

    /// `Ok(true)` when some recorded copy of the container has the column, `Ok(false)` when none
    /// has it and every copy lists all its fields, `Err(())` when that is not known.
    fn has_field(found: &[&ContainerInfo], column: &str) -> Result<bool, ()> {
        if found
            .iter()
            .any(|c| c.fields.iter().any(|f| f.name == column))
        {
            Ok(true)
        } else if found.iter().any(|c| c.fields_truncated) {
            Err(())
        } else {
            Ok(false)
        }
    }

    /// What is missing from the container a mapping reads: the container itself, or each column
    /// it names that no recorded copy has, or what cannot be known.
    fn own_container<'m>(&self, m: &'m MappingEntry) -> Vec<Missing<'m>> {
        match self.container(&m.source, &m.physical_type) {
            Seen::Absent => vec![Missing::Container],
            Seen::Unknown => vec![Missing::Unknown],
            Seen::Found(found) => m
                .property_map
                .keys()
                .chain(&m.identity)
                .chain(m.asserts.iter().map(|a| &a.key_column))
                .chain(m.asserts.iter().flat_map(|a| a.properties.keys()))
                .chain(m.links.iter().map(|l| &l.column))
                .filter_map(|c| match Self::has_field(&found, c) {
                    Ok(true) => None,
                    Ok(false) => Some(Missing::Column(c)),
                    Err(()) => Some(Missing::Unknown),
                })
                .collect(),
        }
    }

    /// How each column the mapping fills a property from holds that property's type, in every
    /// recorded copy of its container: a renamed column, or one passing through under its name.
    fn type_codes(
        seen: &Seen<'_>,
        def: &OntologyDef,
        m: &MappingEntry,
        mixed: &BTreeSet<String>,
    ) -> Vec<&'static str> {
        let Seen::Found(found) = seen else {
            return vec![];
        };
        Self::filled(found, def, m)
            .filter_map(|(f, prop, pd)| match fit(&f.data_type, pd) {
                Fit::Fits => None,
                // a text property also filled from text holds mixed values: the values decide
                Fit::Breaks if mixed.contains(prop) => Some("ONT-MAP-006"),
                Fit::Breaks => Some("ONT-MAP-005"),
                Fit::Unknown => Some("ONT-MAP-006"),
            })
            .collect()
    }

    /// Each column of the found container that fills a property of the mapping's class, with
    /// that property's name and definition.
    fn filled<'a>(
        found: &'a [&'a ContainerInfo],
        def: &'a OntologyDef,
        m: &'a MappingEntry,
    ) -> impl Iterator<Item = (&'a FieldInfo, &'a String, &'a PropertyDef)> + 'a {
        let class = def.classes.get(&m.class);
        found.iter().flat_map(|c| &c.fields).filter_map(move |f| {
            let prop = m.property_map.get(&f.name).unwrap_or(&f.name);
            if !class?.properties.contains(prop) {
                return None;
            }
            Some((f, prop, def.property_defs.get(prop)?))
        })
    }

    /// The text properties whose columns disagree: filled from text (or from a column whose
    /// type does not say), or from columns of more than one type. A number or a flag mapped to
    /// one of these is one of mixed values, as a draft widening sources that disagree makes it,
    /// not a mistyped mapping. A text property filled only from integers is not mixed.
    fn mixed_text(&self, def: &OntologyDef) -> BTreeSet<String> {
        let mut kinds: BTreeMap<String, (BTreeSet<String>, bool)> = BTreeMap::new();
        for m in def.mappings.iter().filter(|m| m.source != "native") {
            if let Seen::Found(found) = self.container(&m.source, &m.physical_type) {
                for (f, prop, pd) in Self::filled(&found, def, m) {
                    if pd.value_type == "Text" {
                        let (families, holds) = kinds.entry(prop.clone()).or_default();
                        families.insert(format!("{:?}", family(&f.data_type)));
                        *holds |= fit(&f.data_type, pd) != Fit::Breaks;
                    }
                }
            }
        }
        kinds
            .into_iter()
            .filter(|(_, (families, holds))| *holds || families.len() > 1)
            .map(|(p, _)| p)
            .collect()
    }

    /// The codes one mapping earns, once each, in code order.
    fn mapping_codes(
        &self,
        def: &OntologyDef,
        m: &MappingEntry,
        mixed: &BTreeSet<String>,
    ) -> BTreeSet<&'static str> {
        let mut codes: BTreeSet<&'static str> = self
            .own_container(m)
            .into_iter()
            .map(|f| match f {
                Missing::Container => "ONT-MAP-001",
                Missing::Column(_) => "ONT-MAP-002",
                Missing::Unknown => "ONT-MAP-003",
            })
            .collect();
        codes.extend(Self::type_codes(
            &self.container(&m.source, &m.physical_type),
            def,
            m,
            mixed,
        ));
        for l in &m.links {
            match self.container(&l.target_source, &l.target_type) {
                Seen::Absent => {
                    codes.insert("ONT-REL-004");
                }
                Seen::Unknown => {
                    codes.insert("ONT-MAP-003");
                }
                Seen::Found(found) => match Self::has_field(&found, &l.target_column) {
                    Ok(false) => {
                        codes.insert("ONT-REL-004");
                    }
                    Err(()) => {
                        codes.insert("ONT-MAP-003");
                    }
                    Ok(true) => {
                        // a 1:1 or N:1 row links to the one target its key names (scoped to domain first)
                        let matching_rel = def
                            .relationship(&l.name, Some(&m.class))
                            .or_else(|| def.relationship(&l.name, None));
                        let needs_unique_target = matching_rel.is_some_and(|r| {
                            matches!(
                                r.cardinality,
                                Some(Cardinality::OneToOne | Cardinality::ManyToOne)
                            )
                        });
                        let needs_unique_source = matching_rel
                            .is_some_and(|r| matches!(r.cardinality, Some(Cardinality::OneToOne)));
                        let source_unique = !needs_unique_source
                            || matches!(self.container(&m.source, &m.physical_type), Seen::Found(own) if unique(&own, &l.column));
                        if (needs_unique_target && !unique(&found, &l.target_column))
                            || !source_unique
                        {
                            codes.insert("ONT-REL-005");
                        }
                    }
                },
            }
        }
        codes
    }
}

/// A mapped container or column that the scope's recorded schemas no longer have.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Gone {
    /// The class the mapping fills.
    pub class: String,
    /// The mapping's source kind.
    pub source: String,
    pub container: String,
    /// The column, or `None` when the whole container is gone.
    pub field: Option<String>,
    /// `ONT-MAP-001` for a container, `ONT-MAP-002` for a column.
    pub code: &'static str,
}

/// How the published mappings stand against the recorded schemas.
#[derive(Debug, Default)]
pub(crate) struct Drift {
    pub gone: Vec<Gone>,
    /// Some mapping could not be checked: a schema is not recorded or was cut short.
    pub unknown: bool,
}

/// The mapped containers and columns the `tenant` scope's recorded schemas no longer have: the
/// same reading of each mapping a save's MAP-001 and MAP-002 findings come from.
pub(crate) fn drift(k: &Kernel, tenant: Option<&str>, def: &OntologyDef) -> Result<Drift, String> {
    let schemas = Schemas::load(k, tenant)?;
    let mut gone = BTreeSet::new();
    let mut unknown = false;
    for m in def.mappings.iter().filter(|m| m.source != "native") {
        for f in schemas.own_container(m) {
            let (field, code) = match f {
                Missing::Container => (None, "ONT-MAP-001"),
                Missing::Column(c) => (Some(c.to_string()), "ONT-MAP-002"),
                Missing::Unknown => {
                    unknown = true;
                    continue;
                }
            };
            gone.insert(Gone {
                class: m.class.clone(),
                source: m.source.clone(),
                container: super::container_of(&m.source, &m.physical_type).to_string(),
                field,
                code,
            });
        }
    }
    Ok(Drift {
        gone: gone.into_iter().collect(),
        unknown,
    })
}

/// POST /api/v1/sources/drift, MCP `source_drift_preview` — read-only per-source
/// schema drift preview against the active ontology. Never mutates snapshots,
/// proposals, or the published ontology (P1-2).
pub(crate) fn tool_source_drift_preview(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    let o = super::args_obj(args)?;
    let source = super::name_arg(o.get("source"), "source")?;
    let tenant = super::tenant_arg(o)?;
    let src = super::find_source(k, &source, tenant.as_deref())?;
    let snapshot = super::store::latest_snapshot(k, &src)?.ok_or_else(|| {
        format!(
            "source {source} has {} - discover it first",
            super::NO_SCHEMA
        )
    })?;
    let Some((ont_ko, _)) = crate::http::active_ontology_for(k, tenant.as_deref()) else {
        return Ok(crate::json!({
            "source": source,
            "ontology_version": null,
            "has_drift": false,
            "unknown": false,
            "removed_containers": [],
            "added_containers": snapshot.containers.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            "removed_columns": [],
            "added_columns": [],
            "type_drift": [],
            "broken_links": [],
            "uniqueness_drift": [],
        }));
    };
    let def = OntologyDef::from_property_map(&ont_ko.properties).map_err(|e| e.to_string())?;
    let schemas = Schemas::load(k, tenant.as_deref())?;
    let snap_by_name: BTreeMap<&str, &ContainerInfo> = snapshot
        .containers
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let mapped_containers: BTreeSet<String> = def
        .mappings
        .iter()
        .filter(|m| m.source == source)
        .map(|m| super::container_of(&m.source, &m.physical_type).to_string())
        .collect();
    let added_containers: Vec<String> = snapshot
        .containers
        .iter()
        .filter(|c| !mapped_containers.contains(&c.name))
        .map(|c| c.name.clone())
        .collect();
    let mut removed_containers = Vec::new();
    let mut removed_columns = Vec::new();
    let mut added_columns = Vec::new();
    let mut type_drift = Vec::new();
    let mut broken_links = Vec::new();
    let mut uniqueness_drift = Vec::new();
    let mut unknown = false;

    for m in def.mappings.iter().filter(|m| m.source == source) {
        let cname = super::container_of(&m.source, &m.physical_type);
        let Some(ci) = snap_by_name.get(cname) else {
            if snapshot.truncated {
                unknown = true;
            } else {
                removed_containers.push(crate::json!({
                    "code": "ONT-MAP-001",
                    "class": m.class,
                    "physical_type": m.physical_type,
                    "container": cname,
                }));
            }
            continue;
        };
        let col_by_name: BTreeMap<&str, &aikoql_ingestion::FieldInfo> =
            ci.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        let mut referenced: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();
        for col in m.property_map.keys() {
            referenced
                .entry(col.clone())
                .or_default()
                .push("property_map");
        }
        for col in &m.identity {
            referenced.entry(col.clone()).or_default().push("identity");
        }
        for l in &m.links {
            referenced
                .entry(l.column.clone())
                .or_default()
                .push("link_source");
        }
        for a in &m.asserts {
            referenced
                .entry(a.key_column.clone())
                .or_default()
                .push("assert_key");
            for col in a.properties.keys() {
                referenced
                    .entry(col.clone())
                    .or_default()
                    .push("assert_property");
            }
        }
        for (col, impacts) in &referenced {
            if !col_by_name.contains_key(col.as_str()) {
                if ci.fields_truncated {
                    unknown = true;
                } else {
                    removed_columns.push(crate::json!({
                        "code": "ONT-MAP-002",
                        "class": m.class,
                        "container": cname,
                        "column": col,
                        "impacts": impacts,
                    }));
                }
            }
        }
        let class_props: BTreeSet<&str> = def
            .classes
            .get(&m.class)
            .map(|c| c.properties.iter().map(String::as_str).collect())
            .unwrap_or_default();
        for f in &ci.fields {
            if !referenced.contains_key(&f.name) && !class_props.contains(f.name.as_str()) {
                added_columns.push(crate::json!({
                    "class": m.class,
                    "container": cname,
                    "column": f.name,
                    "data_type": f.data_type,
                }));
            }
        }
        // Check property column type fit.
        for (col, prop) in &m.property_map {
            if let (Some(fi), Some(pd)) =
                (col_by_name.get(col.as_str()), def.property_defs.get(prop))
            {
                match fit(&fi.data_type, pd) {
                    Fit::Breaks => type_drift.push(crate::json!({
                        "code": "ONT-MAP-005",
                        "class": m.class,
                        "container": cname,
                        "column": col,
                        "property": prop,
                        "data_type": fi.data_type,
                        "expected_type": pd.value_type,
                    })),
                    Fit::Unknown => type_drift.push(crate::json!({
                        "code": "ONT-MAP-006",
                        "class": m.class,
                        "container": cname,
                        "column": col,
                        "property": prop,
                        "data_type": fi.data_type,
                        "expected_type": pd.value_type,
                    })),
                    Fit::Fits => {}
                }
            }
        }
        // Outbound links from this source.
        for l in &m.links {
            match schemas.container(&l.target_source, &l.target_type) {
                Seen::Absent => broken_links.push(crate::json!({
                    "code": "ONT-REL-004",
                    "direction": "outbound",
                    "from_source": m.source,
                    "from_type": m.physical_type,
                    "link": l.name,
                    "target_source": l.target_source,
                    "target_type": l.target_type,
                    "target_column": l.target_column,
                })),
                Seen::Unknown => unknown = true,
                Seen::Found(found) => match Schemas::has_field(&found, &l.target_column) {
                    Ok(false) => broken_links.push(crate::json!({
                        "code": "ONT-REL-004",
                        "direction": "outbound",
                        "from_source": m.source,
                        "from_type": m.physical_type,
                        "link": l.name,
                        "target_source": l.target_source,
                        "target_type": l.target_type,
                        "target_column": l.target_column,
                    })),
                    Err(()) => unknown = true,
                    Ok(true) => {
                        let matching_rel = def.relationships.values().find(|r| {
                            r.name == l.name
                                && (r.domain.is_none()
                                    || r.domain.as_deref() == Some(m.class.as_str()))
                        });
                        let needs_unique_target = matching_rel.is_some_and(|r| {
                            matches!(
                                r.cardinality,
                                Some(Cardinality::OneToOne | Cardinality::ManyToOne)
                            )
                        });
                        let needs_unique_source = matching_rel
                            .is_some_and(|r| matches!(r.cardinality, Some(Cardinality::OneToOne)));
                        if (needs_unique_target && !unique(&found, &l.target_column))
                            || (needs_unique_source && !unique(&[*ci], &l.column))
                        {
                            uniqueness_drift.push(crate::json!({
                                "code": "ONT-REL-005",
                                "direction": "outbound",
                                "from_source": m.source,
                                "from_type": m.physical_type,
                                "link": l.name,
                                "target_type": l.target_type,
                                "target_column": l.target_column,
                            }));
                        }
                    }
                },
            }
        }
    }

    // Inbound links from OTHER sources whose target is this source.
    for m in def.mappings.iter().filter(|m| m.source != source) {
        for l in m.links.iter().filter(|l| l.target_source == source) {
            let tname = super::container_of(&source, &l.target_type);
            let Some(ci) = snap_by_name.get(tname) else {
                if snapshot.truncated {
                    unknown = true;
                } else {
                    broken_links.push(crate::json!({
                        "code": "ONT-REL-004",
                        "direction": "inbound",
                        "from_source": m.source,
                        "from_type": m.physical_type,
                        "link": l.name,
                        "target_source": l.target_source,
                        "target_type": l.target_type,
                        "target_column": l.target_column,
                    }));
                }
                continue;
            };
            if !ci.fields.iter().any(|f| f.name == l.target_column) {
                if ci.fields_truncated {
                    unknown = true;
                } else {
                    broken_links.push(crate::json!({
                        "code": "ONT-REL-004",
                        "direction": "inbound",
                        "from_source": m.source,
                        "from_type": m.physical_type,
                        "link": l.name,
                        "target_source": l.target_source,
                        "target_type": l.target_type,
                        "target_column": l.target_column,
                    }));
                }
                continue;
            }
            let matching_rel = def
                .relationship(&l.name, Some(&m.class))
                .or_else(|| def.relationship(&l.name, None));
            let needs_unique_target = matching_rel.is_some_and(|r| {
                matches!(
                    r.cardinality,
                    Some(Cardinality::OneToOne | Cardinality::ManyToOne)
                )
            });
            let needs_unique_source =
                matching_rel.is_some_and(|r| matches!(r.cardinality, Some(Cardinality::OneToOne)));
            let source_not_unique = needs_unique_source
                && matches!(schemas.container(&m.source, &m.physical_type), Seen::Found(own) if !unique(&own, &l.column));
            if (needs_unique_target && !unique(&[*ci], &l.target_column)) || source_not_unique {
                uniqueness_drift.push(crate::json!({
                    "code": "ONT-REL-005",
                    "direction": "inbound",
                    "from_source": m.source,
                    "from_type": m.physical_type,
                    "link": l.name,
                    "target_type": l.target_type,
                    "target_column": l.target_column,
                }));
            }
        }
    }

    let has_drift = !removed_containers.is_empty()
        || !removed_columns.is_empty()
        || !type_drift.is_empty()
        || !broken_links.is_empty()
        || !uniqueness_drift.is_empty();
    Ok(crate::json!({
        "source": source,
        "ontology_version": ont_ko.version,
        "has_drift": has_drift,
        "unknown": unknown,
        "removed_containers": removed_containers,
        "added_containers": added_containers,
        "removed_columns": removed_columns,
        "added_columns": added_columns,
        "type_drift": type_drift,
        "broken_links": broken_links,
        "uniqueness_drift": uniqueness_drift,
    }))
}

/// What the recorded schemas say is missing from a mapping's own container.
enum Missing<'m> {
    Container,
    Column(&'m str),
    Unknown,
}

/// How a column of `data_type` (as its provider records it) holds a property of `pd`'s type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fit {
    /// Every value of the column is a value of the property, exactly.
    Fits,
    /// Some value of the column is not one of the property, or not exactly (`ONT-MAP-005`).
    Breaks,
    /// The column's type does not say (`ONT-MAP-006`).
    Unknown,
}

pub(crate) fn fit(data_type: &str, pd: &aikoql_kernel::knowledge::ontology::PropertyDef) -> Fit {
    use Family::*;
    let Some(want) = Want::of(pd) else {
        // a property type this server does not know is not judged
        return Fit::Fits;
    };
    let fits = |ok: bool| if ok { Fit::Fits } else { Fit::Breaks };
    match (family(data_type), want) {
        (Unknown, _) => Fit::Unknown,
        // a text property holds what arrives as exact text: documents, arrays, decimals, dates.
        // A number or a flag is stored as it arrives, not as text (see `mixed_text`)
        (Int | WideInt | Float | Bool, Want::Text) => Fit::Breaks,
        (Bytes, Want::Text) => Fit::Unknown,
        (_, Want::Text) => Fit::Fits,
        // dates kept as text (SQLite has no date type): the values decide, not the column
        (Text, Want::Timestamp | Want::Date) => Fit::Unknown,
        (Text, _) => Fit::Breaks,
        (Int, w) => fits(match w {
            Want::Int | Want::Float => true,
            Want::Decimal(p, s) => p.saturating_sub(s) >= 19,
            _ => false,
        }),
        // an unsigned 64-bit (or a 128/256-bit) integer may pass what a signed 64-bit one holds
        (WideInt, Want::Int) => Fit::Unknown,
        (WideInt, w) => fits(match w {
            Want::Float => true,
            Want::Decimal(p, s) => p.saturating_sub(s) >= 39,
            _ => false,
        }),
        (Float, w) => fits(w == Want::Float),
        (Decimal(Some((p, s))), Want::Decimal(wp, ws)) => fits(ws >= s && wp - ws >= p - s),
        (Decimal(Some((p, s))), Want::Int) => fits(s == 0 && p <= 18),
        (Decimal(None), Want::Decimal(..) | Want::Int) => Fit::Unknown,
        // a float property declares the value approximate; a decimal-shaped one keeps it exact
        (Decimal(_), Want::Float) => Fit::Fits,
        (Decimal(_), _) => Fit::Breaks,
        (Bool, w) => fits(w == Want::Bool),
        (Date, Want::Date) => Fit::Fits,
        // a timestamp column keeps a time of day a date property would drop
        (Timestamp, Want::Date) => Fit::Breaks,
        (Date | Timestamp, w) => fits(w == Want::Timestamp),
        (Json, w) => fits(w == Want::Json),
        (Bytes, _) => Fit::Breaks,
    }
}

/// What a property's type takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    Int,
    Float,
    /// `(precision, scale)`.
    Decimal(u32, u32),
    Text,
    Bool,
    Timestamp,
    /// A calendar date with no time of day.
    Date,
    Json,
}

impl Want {
    fn of(pd: &aikoql_kernel::knowledge::ontology::PropertyDef) -> Option<Want> {
        Some(match (pd.value_type.as_str(), pd.decimal) {
            ("Int" | "Float", Some((p, s))) => Want::Decimal(p, s.min(p)),
            ("Int", None) => Want::Int,
            ("Float", None) => Want::Float,
            ("Text", _) => Want::Text,
            ("Bool", _) => Want::Bool,
            ("DateTime", _) => Want::Timestamp,
            ("Date", _) => Want::Date,
            ("Json", _) => Want::Json,
            _ => return None,
        })
    }
}

/// What a provider's column type holds, from how the provider spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    /// Fits a signed 64-bit integer.
    Int,
    /// An unsigned 64-bit or a 128/256-bit integer.
    WideInt,
    Float,
    /// `(precision, scale)` when the type states them.
    Decimal(Option<(u32, u32)>),
    Text,
    Bool,
    Date,
    Timestamp,
    /// Documents, maps and arrays.
    Json,
    Bytes,
    /// Several types (a schemaless field), none, or one this server does not know.
    Unknown,
}

fn family(data_type: &str) -> Family {
    let t = data_type.trim().to_ascii_lowercase();
    let members: Vec<Family> = t.split('|').map(|m| scalar(m.trim())).collect();
    match members.split_first() {
        Some((first, rest)) if rest.iter().all(|m| m == first) => *first,
        _ => Family::Unknown,
    }
}

fn scalar(t: &str) -> Family {
    use Family::*;
    // ClickHouse wrappers say nothing about what a value is
    for wrapper in ["nullable(", "lowcardinality("] {
        if let Some(inner) = t.strip_prefix(wrapper).and_then(|r| r.strip_suffix(')')) {
            return scalar(inner.trim());
        }
    }
    let starts = |ps: &[&str]| ps.iter().any(|p| t.starts_with(p));
    if t.is_empty() || t == "null" || t == "any" || t.starts_with("interval") {
        Unknown
    } else if t == "objectid" {
        Text
    } else if starts(&["array", "json", "object", "map(", "tuple(", "document"])
        || t.ends_with("[]")
        || t.ends_with("array")
        || t == "list"
    {
        Json
    } else if starts(&["bytea", "blob", "binary", "varbinary", "bytes", "bindata"]) {
        Bytes
    } else if starts(&["bool"]) {
        Bool
    } else if starts(&["numeric", "decimal"]) {
        Decimal(precision(t))
    } else if starts(&["double", "float", "real"]) {
        Float
    } else if starts(&[
        "uint64", "uint128", "uint256", "int128", "int256", "hugeint",
    ]) {
        WideInt
    } else if starts(&[
        "int",
        "uint",
        "bigint",
        "smallint",
        "tinyint",
        "mediumint",
        "serial",
        "bigserial",
        "smallserial",
        "long",
    ]) {
        Int
    } else if starts(&["timestamp", "datetime", "localdatetime", "zoneddatetime"]) {
        Timestamp
    } else if t == "date" || t == "date32" {
        Date
    } else if starts(&[
        "text",
        "varchar",
        "character",
        "char",
        "nvarchar",
        "string",
        "fixedstring",
        "uuid",
        "enum",
        "citext",
        "clob",
        "tinytext",
        "mediumtext",
        "longtext",
        "objectid",
    ]) {
        Text
    } else {
        Unknown
    }
}

/// `(precision, scale)` of `numeric(p, s)` / `decimal(p)`, and of ClickHouse's `Decimal32(s)`
/// (precision 9; 64: 18, 128: 38, 256: 76), when stated.
fn precision(t: &str) -> Option<(u32, u32)> {
    let (name, rest) = t.split_once('(')?;
    let args = rest.strip_suffix(')')?;
    let bits = [
        ("decimal32", 9),
        ("decimal64", 18),
        ("decimal128", 38),
        ("decimal256", 76),
    ];
    if let Some((_, p)) = bits.iter().find(|(n, _)| name.trim() == *n) {
        let s = args.trim().parse::<u32>().ok()?;
        return (s <= *p).then_some((*p, s));
    }
    let mut nums = args.split(',').map(|n| n.trim().parse::<u32>());
    let p = nums.next()?.ok()?;
    let s = match nums.next() {
        Some(n) => n.ok()?,
        None => 0,
    };
    (nums.next().is_none() && s <= p).then_some((p, s))
}

/// Whether the column is known to be unique in some recorded copy of the container. Where the
/// source would not say (its indexes could not be read), it is not judged.
fn unique(found: &[&ContainerInfo], column: &str) -> bool {
    found.iter().any(|c| {
        c.indexes_unknown.is_some()
            || c.unique_groups
                .iter()
                .any(|g| g.len() == 1 && g[0] == column)
            || c.fields
                .iter()
                .any(|f| f.name == column && (f.is_unique || f.is_primary_key))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::store::record_snapshot;
    use crate::sources::testkit::{kernel, sqlite_source};
    use crate::sources::{with_test_sources, SourceConfig};
    use aikoql_ingestion::{ConnectorMetadata, ContainerInfo, FieldInfo};
    use aikoql_kernel::knowledge::metric::AggFunc;
    use aikoql_kernel::knowledge::ontology::{AssertDef, Cardinality, LinkDef, PropertyDef};
    use aikoql_kernel::{
        Aggregation, ClassDef, DefinitionStatus, MappingEntry, MetricDef, MetricExpr, OnEmpty,
        RelDef, SemanticRef, Value,
    };
    use serde_json::json;

    type Found = Vec<(String, String, Option<usize>)>;
    type Edit = Box<dyn Fn(&mut MappingEntry)>;

    fn field(name: &str, unique: bool) -> FieldInfo {
        FieldInfo {
            name: name.into(),
            data_type: "text".into(),
            is_unique: unique,
            ..Default::default()
        }
    }

    fn table(name: &str, cols: &[&str]) -> ContainerInfo {
        ContainerInfo {
            name: name.into(),
            fields: cols.iter().map(|c| field(c, false)).collect(),
            ..Default::default()
        }
    }

    /// crm: customers(id unique, email), orders(id, customer_id, total); ids and the total are
    /// integers, the email text.
    fn crm() -> ConnectorMetadata {
        let mut customers = table("customers", &["email"]);
        customers.fields.insert(0, field("id", true));
        let mut orders = table("orders", &["id", "customer_id", "total"]);
        for f in customers.fields.iter_mut().chain(orders.fields.iter_mut()) {
            if f.name != "email" {
                f.data_type = "INTEGER".into();
            }
        }
        ConnectorMetadata {
            connector_type: "sqlite".into(),
            label: "crm".into(),
            containers: vec![customers, orders],
            ..Default::default()
        }
    }

    fn mapping(physical: &str, class: &str, columns: &[(&str, &str)]) -> MappingEntry {
        MappingEntry {
            source: "sqlite".into(),
            physical_type: physical.into(),
            class: class.into(),
            property_map: columns
                .iter()
                .map(|(c, p)| (c.to_string(), p.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    fn class(def: &mut OntologyDef, name: &str, props: &[&str]) {
        def.classes.insert(
            name.into(),
            ClassDef {
                name: name.into(),
                properties: props.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            },
        );
        for p in props {
            def.property_defs.insert(
                p.to_string(),
                PropertyDef {
                    name: p.to_string(),
                    value_type: "Int".into(),
                    nullable: true,
                    ..Default::default()
                },
            );
        }
    }

    /// Orders placed by customers, mapped onto crm, with one revenue metric.
    fn shop() -> OntologyDef {
        let mut def = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..Default::default()
        };
        class(&mut def, "Order", &["amount", "customer"]);
        class(&mut def, "Customer", &["email"]);
        def.property_defs.get_mut("email").unwrap().value_type = "Text".into();
        def.insert_relationship(RelDef {
            name: "placed_by".into(),
            domain: Some("Order".into()),
            range: Some("Customer".into()),
            ..Default::default()
        });
        def.mappings = vec![
            mapping("customers", "Customer", &[("email", "email")]),
            mapping(
                "orders",
                "Order",
                &[("total", "amount"), ("customer_id", "customer")],
            ),
        ];
        def.metrics.push(MetricDef {
            id: "revenue".into(),
            name: "Revenue".into(),
            aliases: vec![],
            description: None,
            expression: MetricExpr::Agg {
                func: AggFunc::Sum,
                arg: Box::new(MetricExpr::Property {
                    class: "Order".into(),
                    property: "amount".into(),
                }),
                filter: None,
            },
            grain: vec![SemanticRef::Class("Order".into())],
            dimensions: vec![],
            filters: vec![],
            unit: None,
            aggregation: Some(Aggregation::Additive),
            time: None,
            on_empty: Some(OnEmpty::Zero),
            evidence_refs: vec![],
            certification: None,
            status: DefinitionStatus::Draft,
        });
        assert_eq!(def.diagnostics(), vec![], "the fixture is clean");
        def
    }

    fn found(diags: &[Diagnostic]) -> Found {
        diags
            .iter()
            .map(|d| (d.code().to_string(), d.section().to_string(), d.element()))
            .collect()
    }

    fn admin(tenant: Option<&str>) -> Subject {
        let s = Subject::with_roles("alice", &["admin"]);
        match tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        }
    }

    /// Check `def` in the `tenant` scope with `sources` configured, each recorded with `meta` when
    /// it has one.
    fn run(
        sources: Vec<(SourceConfig, Option<ConnectorMetadata>)>,
        tenant: Option<&str>,
        def: &OntologyDef,
    ) -> Found {
        let k = kernel();
        let configs: Vec<SourceConfig> = sources.iter().map(|(s, _)| s.clone()).collect();
        with_test_sources(configs, vec![], || {
            for (s, meta) in &sources {
                if let Some(m) = meta {
                    record_snapshot(&k, s, m).unwrap();
                }
            }
            found(&check(&k, &admin(tenant), tenant, def).unwrap())
        })
    }

    fn crm_source() -> Vec<(SourceConfig, Option<ConnectorMetadata>)> {
        vec![(sqlite_source("crm", None), Some(crm()))]
    }

    fn at(code: &str, i: usize) -> (String, String, Option<usize>) {
        (code.into(), "mappings".into(), Some(i))
    }

    fn prop(value_type: &str, decimal: Option<(u32, u32)>) -> PropertyDef {
        PropertyDef {
            name: "p".into(),
            value_type: value_type.into(),
            decimal,
            ..Default::default()
        }
    }

    /// The compatibility matrix: each provider's spelling of a column type against each property
    /// type. Exact or widening is a fit; narrowing, inexact or another kind breaks; a type the
    /// column does not state (or several) is unknown.
    /// PR 11: a date-only property takes a date column; a timestamp column would drop its time
    /// of day, and text dates are judged by their values.
    #[test]
    fn a_date_property_takes_a_date_column() {
        let d = prop("Date", None);
        assert_eq!(fit("date", &d), Fit::Fits);
        assert_eq!(fit("timestamp", &d), Fit::Breaks);
        assert_eq!(fit("text", &d), Fit::Unknown);
        assert_eq!(fit("integer", &d), Fit::Breaks);
    }

    #[test]
    fn a_column_type_fits_breaks_or_is_unknown_for_each_property_type() {
        use Fit::*;
        let int = prop("Int", None);
        let float = prop("Float", None);
        let text = prop("Text", None);
        let boolean = prop("Bool", None);
        let ts = prop("DateTime", None);
        let json = prop("Json", None);
        let money = prop("Float", Some((12, 2)));
        let cases: &[(&str, &PropertyDef, Fit)] = &[
            // integers: every provider's spelling
            ("integer", &int, Fits),
            ("INTEGER", &int, Fits),
            ("bigint", &int, Fits),
            ("Int64", &int, Fits),
            ("Nullable(Int32)", &int, Fits),
            ("UInt8", &int, Fits),
            ("int", &int, Fits),
            ("long", &int, Fits),
            ("Long", &int, Fits),
            ("serial", &int, Fits),
            // widening
            ("integer", &float, Fits),
            ("bigint", &money, Breaks), // 19 digits do not fit 10 before the point
            ("integer", &prop("Int", Some((20, 0))), Fits),
            ("numeric(10,2)", &money, Fits),
            ("numeric(12,2)", &money, Fits),
            ("Decimal(9, 1)", &money, Fits),
            ("numeric(14,2)", &money, Breaks), // more digits before the point
            ("numeric(10,4)", &money, Breaks), // more after it: rounded
            ("numeric", &money, Unknown),      // no stated precision
            ("decimal", &money, Unknown),
            ("numeric(10,0)", &int, Fits),
            ("numeric(10,2)", &int, Breaks),
            ("numeric(30,0)", &int, Breaks),
            ("date", &ts, Fits),
            ("timestamp with time zone", &ts, Fits),
            ("DateTime64(3)", &ts, Fits),
            ("Date", &ts, Fits),
            // inexact or another kind
            ("double precision", &money, Breaks),
            ("REAL", &money, Breaks),
            ("numeric(10,2)", &float, Fits), // a float property declares the value approximate
            ("double precision", &int, Breaks),
            ("double", &float, Fits),
            ("Float64", &float, Fits),
            ("text", &int, Breaks),
            ("varchar(20)", &float, Breaks),
            ("String", &money, Breaks),
            ("LowCardinality(String)", &boolean, Breaks),
            ("boolean", &boolean, Fits),
            ("Bool", &boolean, Fits),
            ("boolean", &int, Breaks),
            ("integer", &text, Breaks),
            ("text", &text, Fits),
            ("character varying(40)", &text, Fits),
            ("string", &text, Fits),
            ("uuid", &text, Fits),
            ("Enum8('a' = 1, 'b' = 2)", &text, Fits),
            ("bytea", &text, Unknown), // no property type holds bytes
            ("BLOB", &text, Unknown),
            ("bytea", &int, Breaks),
            ("jsonb", &json, Fits),
            ("object", &json, Fits),
            ("ObjectId", &text, Fits),
            ("jsonb", &text, Fits), // documents and arrays arrive as their text
            ("text[]", &text, Fits),
            ("numeric(40,10)", &text, Fits), // an exact decimal kept as text
            ("timestamp", &text, Fits),
            ("double precision", &text, Breaks),
            ("boolean", &text, Breaks),
            // ClickHouse: DecimalN(scale), wide integers
            ("Decimal32(2)", &prop("Float", Some((9, 2))), Fits),
            ("Decimal64(4)", &money, Breaks), // scale 4 into 2
            ("Decimal128(2)", &prop("Float", Some((38, 2))), Fits),
            ("Decimal32(2)", &money, Fits),
            ("UInt64", &int, Unknown),
            ("UInt64", &float, Fits),
            ("Int128", &int, Unknown),
            ("UInt32", &int, Fits),
            ("timestamp", &int, Breaks),
            // dates kept as text (SQLite has no date type): the values decide, not the column
            ("TEXT", &ts, Unknown),
            // schemaless: several types, or none
            ("string|int", &int, Unknown),
            ("int|long", &int, Fits),
            ("Null", &int, Unknown),
            ("Any", &text, Unknown),
            ("", &int, Unknown),
            ("Array(Int32)", &int, Breaks),
            ("geometry", &text, Unknown),
            // a property type this server does not know is not judged
            ("text", &prop("Point", None), Fits),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(t, p, want)| fit(t, p) != *want)
            .map(|(t, p, want)| {
                format!(
                    "{t} -> {} {:?}: want {want:?}, got {:?}",
                    p.value_type,
                    p.decimal,
                    fit(t, p)
                )
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Seeded: any spelling (hostile pieces, wrappers, unions, odd precisions) classifies
    /// without panicking, the same way every time; a decimal column that fits a decimal property
    /// fits every wider one; and a union of one type reads as that type.
    #[test]
    fn column_types_classify_soundly_whatever_the_spelling_fuzz() {
        use crate::params::fuzz_support::{Rng, NASTY};
        let parts = [
            "int",
            "numeric",
            "decimal",
            "text",
            "Nullable(",
            "LowCardinality(",
            ")",
            "(",
            ",",
            "|",
            " ",
            "array",
            "[]",
            "18",
            "38",
            "0",
            "-1",
            "4294967296",
            "date",
            "time",
            "interval",
            "json",
            "bool",
            "double",
            "uuid",
            "Point",
            "any",
            "null",
        ];
        let props = [
            prop("Int", None),
            prop("Float", None),
            prop("Text", None),
            prop("Bool", None),
            prop("DateTime", None),
            prop("Json", None),
            prop("Float", Some((10, 2))),
            prop("Int", Some((38, 0))),
            prop("Float", Some((0, 0))),
            prop("Float", Some((3, 9))),
        ];
        let mut r = Rng(0x7e5_c01d);
        for _ in 0..20_000 {
            let mut t = String::new();
            for _ in 0..r.below(6) {
                if r.below(4) == 0 {
                    t.push_str(NASTY[r.below(NASTY.len())]);
                } else {
                    t.push_str(parts[r.below(parts.len())]);
                }
            }
            for p in &props {
                assert_eq!(fit(&t, p), fit(&t, p), "{t:?}");
            }
            assert_eq!(
                fit(&format!("{t}|{t}"), &props[0]),
                fit(&t, &props[0]),
                "{t:?}"
            );
        }
        for _ in 0..5_000 {
            let (p, s) = (r.below(40) as u32, r.below(40) as u32);
            let (dp, ds) = (r.below(10) as u32, r.below(10) as u32);
            let col = format!("numeric({p},{s})");
            if fit(&col, &prop("Float", Some((p, s)))) == Fit::Fits {
                let wider = prop("Float", Some((p + dp + ds, s + ds)));
                assert_eq!(fit(&col, &wider), Fit::Fits, "{col} -> {:?}", wider.decimal);
            }
        }
    }

    /// Column types as providers spell them, declared and observed.
    const DRAFT_TYPES: &[&str] = &[
        "integer",
        "bigint",
        "smallint",
        "numeric(10,2)",
        "numeric",
        "double precision",
        "real",
        "text",
        "character varying(40)",
        "boolean",
        "date",
        "timestamp with time zone",
        "timestamp without time zone",
        "jsonb",
        "json",
        "uuid",
        "bytea",
        "text[]",
        "integer[]",
        "interval",
        "INTEGER",
        "TEXT",
        "REAL",
        "BLOB",
        "NUMERIC",
        "Int64",
        "UInt8",
        "Float64",
        "Decimal(18, 4)",
        "String",
        "Nullable(String)",
        "LowCardinality(String)",
        "DateTime",
        "DateTime64(3)",
        "Date",
        "Array(Int32)",
        "Bool",
        "Enum8('a' = 1)",
        "Decimal64(4)",
        "UInt64",
        // the MongoDB and Neo4j spellings from here on are observed, not declared
        "Int32",
        "Int64|String",
        "String",
        "Double",
        "Decimal128",
        "Boolean",
        "ObjectId",
        "Timestamp",
        "Object",
        "Array",
        "Long",
        "Double|Long",
        "StringArray",
        "LocalDateTime",
        "Point",
        "Null",
        "Any",
    ];

    /// What the draft makes of a source is never refused by the column-type check: for every
    /// type spelling a provider records, the property type the draft gives the column holds it.
    #[test]
    fn a_drafted_ontology_never_breaks_its_own_column_types() {
        let types = DRAFT_TYPES;
        let schemaless = types.iter().position(|t| *t == "Int32").unwrap();
        let meta = ConnectorMetadata {
            connector_type: "postgres".into(),
            label: "crm".into(),
            containers: vec![ContainerInfo {
                name: "everything".into(),
                fields: types
                    .iter()
                    .enumerate()
                    .map(|(i, t)| FieldInfo {
                        name: format!("c{i}"),
                        data_type: t.to_string(),
                        nullable: true,
                        provenance: if i >= schemaless {
                            aikoql_ingestion::Provenance::Observed
                        } else {
                            Default::default()
                        },
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let draft = aikoql_ingestion::definition_from_sources(
            &[aikoql_ingestion::SourceInput {
                name: "crm",
                kind: "postgres",
                meta: &meta,
                admit: &aikoql_ingestion::NO_ADMIT,
            }],
            &[],
        );
        let props =
            crate::helpers::parse_properties(&json!({"properties": draft.definition})).unwrap();
        let def = OntologyDef::from_property_map(&props).unwrap();
        let broken: Vec<String> = meta.containers[0]
            .fields
            .iter()
            .filter_map(|f| {
                let pd = def.property_defs.get(&f.name)?;
                (fit(&f.data_type, pd) == Fit::Breaks)
                    .then(|| format!("{} -> {} {:?}", f.data_type, pd.value_type, pd.decimal))
            })
            .collect();
        assert!(broken.is_empty(), "{broken:#?}");
        let found = run(vec![(sqlite_source("crm", None), Some(meta))], None, &def);
        assert!(
            !found.iter().any(|(c, _, _)| c == "ONT-MAP-005"),
            "{found:?}"
        );
    }

    /// Seeded: two sources with a same-named column of different types (an integer `id` in one, a
    /// text one in the other). The draft gives the property one type, widening with a warning;
    /// its own mappings never break that type, so drafting from several sources still publishes.
    #[test]
    fn a_draft_from_sources_that_disagree_never_breaks_its_own_types() {
        let mut rng = crate::params::fuzz_support::Rng(0x0d5_c0de);
        let mut pairs = vec![
            ("integer", "ObjectId"),
            ("Long", "String"),
            ("integer", "text"),
        ];
        for _ in 0..300 {
            let a = DRAFT_TYPES[rng.below(DRAFT_TYPES.len())];
            let b = DRAFT_TYPES[rng.below(DRAFT_TYPES.len())];
            pairs.push((a, b));
        }
        let meta = |kind: &str, t: &str| ConnectorMetadata {
            connector_type: kind.into(),
            label: kind.into(),
            containers: vec![ContainerInfo {
                name: format!("{kind}_things"),
                fields: vec![FieldInfo {
                    name: "id".into(),
                    data_type: t.to_string(),
                    nullable: true,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut checked = 0;
        for (a, b) in pairs {
            let (ma, mb) = (meta("postgres", a), meta("mongodb", b));
            let draft = aikoql_ingestion::definition_from_sources(
                &[
                    aikoql_ingestion::SourceInput {
                        name: "pg",
                        kind: "postgres",
                        meta: &ma,
                        admit: &aikoql_ingestion::NO_ADMIT,
                    },
                    aikoql_ingestion::SourceInput {
                        name: "mongo",
                        kind: "mongodb",
                        meta: &mb,
                        admit: &aikoql_ingestion::NO_ADMIT,
                    },
                ],
                &[],
            );
            let props =
                crate::helpers::parse_properties(&json!({"properties": draft.definition})).unwrap();
            let def = OntologyDef::from_property_map(&props).unwrap();
            let Some(pd) = def.property_defs.get("id") else {
                continue;
            };
            if (a, b) == ("integer", "text") {
                assert_eq!(pd.value_type, "Text", "disagreeing types widen to text");
            }
            let found = run(
                vec![
                    (sqlite_source("pg", None), Some(ma.clone())),
                    (sqlite_source("mongo", None), Some(mb.clone())),
                ],
                None,
                &def,
            );
            assert!(
                !found.iter().any(|(c, _, _)| c == "ONT-MAP-005"),
                "{a} + {b} as {} {:?}: {found:?}",
                pd.value_type,
                pd.decimal
            );
            checked += 1;
        }
        assert!(checked >= 280, "only {checked} pairs drafted an id");
    }

    /// A save refuses a new mapping whose column cannot hold the property, and warns where the
    /// column's type does not say; a renamed and a passed-through column are both read.
    #[test]
    fn a_mapped_column_of_another_type_is_found() {
        let mut def = shop();
        let mut crm = crm();
        crm.containers[1].fields[2].data_type = "text".into(); // orders.total
        let src = || vec![(sqlite_source("crm", None), Some(crm.clone()))];
        assert_eq!(run(src(), None, &def), vec![at("ONT-MAP-005", 1)]);
        crm.containers[1].fields[2].data_type = "string|int".into();
        let src = || vec![(sqlite_source("crm", None), Some(crm.clone()))];
        assert_eq!(run(src(), None, &def), vec![at("ONT-MAP-006", 1)]);
        // a column the map does not rename is read under its own name
        def.classes
            .get_mut("Order")
            .unwrap()
            .properties
            .push("total".into());
        def.property_defs.insert("total".into(), prop("Bool", None));
        def.mappings[1].property_map.remove("total");
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-MAP-005", 1)]);
        // an integer column alone in a text property: stored as a number, so refused
        def.property_defs.insert("total".into(), prop("Text", None));
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-MAP-005", 1)]);
        // the property also filled from a text column holds mixed values, as a draft widening
        // disagreeing sources to text makes it: the values decide
        def.classes
            .get_mut("Customer")
            .unwrap()
            .properties
            .push("total".into());
        def.mappings[0]
            .property_map
            .insert("email".into(), "total".into());
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-MAP-006", 1)]);
    }

    #[test]
    fn a_mapping_that_matches_its_recorded_source_is_clean() {
        assert_eq!(run(crm_source(), None, &shop()), vec![]);
    }

    #[test]
    fn a_container_missing_from_a_known_schema_is_an_error() {
        let mut def = shop();
        def.mappings.push(mapping("invoices", "Order", &[]));
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-MAP-001", 2)]);
    }

    #[test]
    fn every_column_a_mapping_names_must_exist() {
        let cases: Vec<Edit> = vec![
            Box::new(|m| {
                m.property_map.insert("phone".into(), "email".into());
            }),
            Box::new(|m| m.identity = vec!["nope".into()]),
            Box::new(|m| {
                m.asserts = vec![AssertDef {
                    class: "Customer".into(),
                    key_column: "nope".into(),
                    ..Default::default()
                }]
            }),
            Box::new(|m| {
                m.asserts = vec![AssertDef {
                    class: "Customer".into(),
                    key_column: "id".into(),
                    properties: [("nope".to_string(), "email".to_string())].into(),
                    ..Default::default()
                }]
            }),
            Box::new(|m| {
                m.links = vec![LinkDef {
                    name: "placed_by".into(),
                    column: "nope".into(),
                    target_source: "sqlite".into(),
                    target_type: "customers".into(),
                    target_column: "id".into(),
                    ..Default::default()
                }]
            }),
        ];
        for (n, edit) in cases.iter().enumerate() {
            let mut def = shop();
            edit(&mut def.mappings[0]);
            assert_eq!(
                run(crm_source(), None, &def),
                vec![at("ONT-MAP-002", 0)],
                "case {n}"
            );
        }
    }

    #[test]
    fn a_schema_not_recorded_or_cut_short_is_only_a_warning() {
        let unknown = vec![at("ONT-MAP-003", 0), at("ONT-MAP-003", 1)];
        // no source of the kind, or one never discovered
        assert_eq!(run(vec![], None, &shop()), unknown);
        assert_eq!(
            run(vec![(sqlite_source("crm", None), None)], None, &shop()),
            unknown
        );
        // the container list was cut: a missing container was not seen
        let mut def = shop();
        def.mappings.push(mapping("invoices", "Order", &[]));
        let mut cut = crm();
        cut.truncated = true;
        assert_eq!(
            run(vec![(sqlite_source("crm", None), Some(cut))], None, &def),
            vec![at("ONT-MAP-003", 2)]
        );
        // the field list was cut: a missing field was not seen
        let mut def = shop();
        def.mappings[0]
            .property_map
            .insert("phone".into(), "email".into());
        let mut cut = crm();
        cut.containers[0].fields_truncated = true;
        assert_eq!(
            run(vec![(sqlite_source("crm", None), Some(cut))], None, &def),
            vec![at("ONT-MAP-003", 0)]
        );
    }

    #[test]
    fn native_mappings_are_not_source_mappings() {
        let mut def = shop();
        def.mappings.push(MappingEntry {
            source: "native".into(),
            ..mapping("Note", "Order", &[("x", "amount")])
        });
        assert_eq!(
            run(vec![], None, &def),
            vec![at("ONT-MAP-003", 0), at("ONT-MAP-003", 1)]
        );
    }

    #[test]
    fn another_tenants_source_is_never_consulted() {
        // tenant B's crm has `customers`: tenant A's mapping is unknown, not checked against it
        let b = vec![(sqlite_source("crm", Some("b")), Some(crm()))];
        let mut def = shop();
        def.mappings.truncate(1);
        let mut gone = def.clone();
        gone.mappings[0].physical_type = "invoices".into();
        assert_eq!(run(b.clone(), Some("a"), &def), vec![at("ONT-MAP-003", 0)]);
        assert_eq!(run(b.clone(), Some("a"), &gone), vec![at("ONT-MAP-003", 0)]);
        // and the scope without a tenant does not see tenant B's either
        assert_eq!(run(b, None, &gone), vec![at("ONT-MAP-003", 0)]);
    }

    #[test]
    fn any_source_of_the_kind_may_hold_the_container() {
        let mut invoices = table("invoices", &["id"]);
        invoices.fields[0].data_type = "integer".into();
        let shop_db = ConnectorMetadata {
            containers: vec![invoices],
            ..crm()
        };
        let mut def = shop();
        def.mappings
            .push(mapping("invoices", "Order", &[("id", "amount")]));
        let both = vec![
            (sqlite_source("crm", None), Some(crm())),
            (sqlite_source("shop", None), Some(shop_db)),
        ];
        assert_eq!(run(both, None, &def), vec![]);
    }

    fn link(target_type: &str, target_column: &str) -> LinkDef {
        LinkDef {
            name: "placed_by".into(),
            column: "customer_id".into(),
            target_source: "sqlite".into(),
            target_type: target_type.into(),
            target_column: target_column.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_link_must_name_a_target_that_exists() {
        for (ty, col) in [("clients", "id"), ("customers", "nope")] {
            let mut def = shop();
            def.mappings[1].links = vec![link(ty, col)];
            assert_eq!(
                run(crm_source(), None, &def),
                vec![at("ONT-REL-004", 1)],
                "{ty}.{col}"
            );
        }
        let mut def = shop();
        def.mappings[1].links = vec![link("customers", "id")];
        assert_eq!(run(crm_source(), None, &def), vec![]);
        // a target in a source kind with no recorded schema is unknown
        let mut def = shop();
        def.mappings[1].links = vec![LinkDef {
            target_source: "postgres".into(),
            ..link("customers", "id")
        }];
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-MAP-003", 1)]);
    }

    /// PR 11: an `N:1` link is a reference: each row's edge goes to the one target whose key
    /// matches, so its target column must be unique too.
    #[test]
    fn a_many_to_one_link_needs_a_unique_target_column() {
        let mut def = shop();
        def.insert_relationship(RelDef {
            name: "placed_by".into(),
            domain: Some("Order".into()),
            range: Some("Customer".into()),
            cardinality: Some(Cardinality::ManyToOne),
            ..Default::default()
        });
        def.mappings[1].links = vec![link("customers", "email")];
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-REL-005", 1)]);
        def.mappings[1].links = vec![link("customers", "id")];
        assert_eq!(run(crm_source(), None, &def), vec![]);
    }

    #[test]
    fn a_one_to_one_link_needs_a_unique_target_column() {
        let one_to_one = |def: &mut OntologyDef| {
            def.insert_relationship(RelDef {
                name: "placed_by".into(),
                domain: Some("Order".into()),
                range: Some("Customer".into()),
                cardinality: Some(Cardinality::OneToOne),
                ..Default::default()
            });
        };
        let mut def = shop();
        one_to_one(&mut def);
        def.mappings[1].links = vec![link("customers", "email")];
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-REL-005", 1)]);
        // A 1:1 link also requires the source column to be unique.
        def.mappings[1].links = vec![link("customers", "id")];
        assert_eq!(run(crm_source(), None, &def), vec![at("ONT-REL-005", 1)]);
        // With unique source column, unique target column passes cleanly.
        let mut keyed = crm();
        keyed.containers[1].unique_groups = vec![vec!["customer_id".into()]];
        def.mappings[1].links = vec![link("customers", "id")];
        assert_eq!(
            run(
                vec![(sqlite_source("crm", None), Some(keyed.clone()))],
                None,
                &def
            ),
            vec![]
        );
        // a unique group or primary key counts as unique too
        keyed.containers[0].unique_groups = vec![vec!["email".into()]];
        def.mappings[1].links = vec![link("customers", "email")];
        assert_eq!(
            run(vec![(sqlite_source("crm", None), Some(keyed))], None, &def),
            vec![]
        );
    }

    /// A deployed rule hiding `props` of `ty` from every principal.
    fn hide(k: &Kernel, ty: &str, props: &[&str]) {
        let mut req = aikoql_kernel::RememberRequest::create(
            Subject::with_roles("root", &["admin"]),
            aikoql_kernel::Metadata {
                type_name: "aikoql:policy".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        let t = |s: &str| Value::Text(s.into());
        for (key, v) in [
            ("name", t("hide")),
            ("effect", t("deny")),
            ("action", t("read")),
            ("resource_type", t(ty)),
        ] {
            req.properties.insert(key.into(), v);
        }
        req.properties.insert(
            "properties".into(),
            Value::List(props.iter().map(|s| t(s)).collect()),
        );
        k.remember(req).unwrap();
    }

    #[test]
    fn a_metric_reading_a_hidden_property_is_a_warning_for_that_caller() {
        // hidden on the class, or on the container its rows are imported as
        for (ty, prop) in [("Order", "amount"), ("orders", "total")] {
            let k = kernel();
            hide(&k, ty, &[prop]);
            let out = with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
                record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
                found(&check(&k, &admin(None), None, &shop()).unwrap())
            });
            assert_eq!(
                out,
                vec![("ONT-SEC-002".into(), "metrics".into(), Some(0))],
                "{ty}.{prop}"
            );
        }
        // a rule on another property is not about the metric
        let k = kernel();
        hide(&k, "orders", &["customer_id"]);
        let out = with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            found(&check(&k, &admin(None), None, &shop()).unwrap())
        });
        assert_eq!(out, vec![]);
    }

    // ---- the save path ----

    fn def_json(def: &OntologyDef) -> serde_json::Value {
        crate::helpers::value_to_json(&Value::Map(def.to_property_map()))
    }

    fn save(
        k: &Kernel,
        def: &OntologyDef,
        version: Option<u64>,
    ) -> Result<serde_json::Value, String> {
        let mut args = json!({"definition": def_json(def), "subject": "alice", "roles": ["admin"]});
        if let Some(v) = version {
            args["expected_version"] = json!(v);
        }
        crate::tools::tool_save_ontology(k, &args)
    }

    fn warnings(out: &serde_json::Value) -> String {
        out["warnings"].to_string()
    }

    #[test]
    fn a_save_refuses_a_new_mapping_to_a_missing_container_and_reports_warnings() {
        // a save republishes the process-wide ontology slot; taken before the sources lock, as elsewhere
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            let mut bad = shop();
            bad.mappings.push(mapping("invoices", "Order", &[]));
            let err = save(&k, &bad, None).expect_err("refused");
            assert!(err.contains("ONT-MAP-001"), "{err}");
            // an unknown source kind saves, with a warning
            let mut unknown = shop();
            unknown.mappings.push(MappingEntry {
                source: "postgres".into(),
                ..mapping("invoices", "Order", &[])
            });
            let out = save(&k, &unknown, None).expect("saved");
            assert!(warnings(&out).contains("ONT-MAP-003"), "{out}");
        });
    }

    /// A mapping the save leaves as it was is still judged anew when the property it fills
    /// changes type: retyping `customer` to a boolean under an integer column is refused.
    #[test]
    fn retyping_a_mapped_property_is_checked_against_its_column() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            let out = save(&k, &shop(), None).expect("saved");
            let v = out["version"].as_u64().unwrap();
            let mut retyped = shop();
            retyped
                .property_defs
                .get_mut("customer")
                .unwrap()
                .value_type = "Bool".into();
            let err = save(&k, &retyped, Some(v)).expect_err("refused");
            assert!(err.contains("ONT-MAP-005"), "{err}");
            // an unrelated edit under the same columns still saves
            let mut edited = shop();
            edited.classes.get_mut("Order").unwrap().description = Some("an order".into());
            save(&k, &edited, Some(v)).expect("an unrelated edit saves");
        });
    }

    /// A metric is not a class: a MATCH that names one where a class goes is refused with a code
    /// that points at metric_query, never answered with no rows.
    #[test]
    fn a_query_naming_a_metric_is_refused_not_answered_empty() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        use aikoql_kernel::knowledge::definitions::{TermAlias, TermDef};
        let mut def = shop();
        def.metrics[0].aliases.push(TermAlias {
            text: "Sales".into(),
            ..Default::default()
        });
        def.terms.push(TermDef {
            id: "turnover".into(),
            label: "Turnover".into(),
            aliases: vec![],
            description: None,
            refers_to: SemanticRef::Metric("revenue".into()),
            locale: None,
            domain: None,
            evidence_refs: vec![],
            status: DefinitionStatus::Draft,
        });
        save(&k, &def, None).expect("saved");
        let empty = crate::OntologyRegistry::empty();
        let alice = Subject::with_roles("alice", &["admin"]);
        let ask = |q: &str| {
            crate::http::aikoql_endpoint(
                &k,
                q,
                &alice,
                None,
                &empty,
                crate::semantic_query::Mode::Semantic,
            )
        };
        let e = ask("MATCH revenue RETURN *").expect_err("a metric is not a class");
        assert!(e.contains("AIKOQL1053") && e.contains("revenue"), "{e}");
        assert!(e.contains("metric_query"), "{e}");
        // by its name, an alias, or a term that means it
        for name in ["Revenue", "Sales", "Turnover"] {
            let e = ask(&format!("MATCH {name} RETURN *")).expect_err(name);
            assert!(e.contains("AIKOQL1053") && e.contains(name), "{e}");
        }
        // a type nothing names, holding nothing, is unknown (AIKOQL-004), never AIKOQL1053
        let e = ask("MATCH some_table RETURN *").unwrap_err();
        assert!(e.starts_with(crate::error_codes::UNKNOWN_CONCEPT), "{e}");
    }

    /// Rediscovery publishes through the same server checks a save runs: a discovered mapping to
    /// a container the source's recorded schema does not have is reported. Discovery describes
    /// what is stored, so it is a warning there, never a refusal.
    #[test]
    fn rediscovery_reports_what_the_server_checks_find() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            let mut r = aikoql_kernel::RememberRequest::create(
                aikoql_kernel::KnowledgeContext::new(Subject::with_roles("alice", &["admin"])),
                aikoql_kernel::Metadata {
                    type_name: "invoices".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec!["imported".into(), "source:crm".into()],
                },
            );
            r.properties
                .insert("total".into(), aikoql_kernel::Value::Int(3));
            // an imported row: only the importer's path may write its provenance tags
            k.remember_imported(r, &aikoql_kernel::ImportGrant::for_importer())
                .unwrap();
            let out = crate::tools::tool_discover_ontology(
                &k,
                &json!({"subject": "alice", "roles": ["admin"]}),
            )
            .expect("rediscovery publishes");
            assert_eq!(out["saved"], true, "{out}");
            assert!(warnings(&out).contains("ONT-MAP-001"), "{out}");
        });
    }

    #[test]
    fn a_kernel_warning_is_reported_by_the_save() {
        // a save republishes the process-wide ontology slot; taken before the sources lock, as elsewhere
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let mut def = shop();
        def.metrics.push(MetricDef {
            id: "halved".into(),
            aggregation: Some(Aggregation::Derived),
            expression: MetricExpr::Arith {
                op: aikoql_kernel::knowledge::metric::ArithOp::Div,
                left: Box::new(MetricExpr::Metric("revenue".into())),
                right: Box::new(MetricExpr::Literal {
                    value: aikoql_kernel::knowledge::metric::Literal::Int(0),
                    unit: None,
                    currency: None,
                }),
            },
            ..def.metrics[0].clone()
        });
        let out = with_test_sources(vec![], vec![], || save(&k, &def, None)).expect("saved");
        assert!(warnings(&out).contains("ONT-METRIC-002"), "{out}");
    }

    #[test]
    fn source_drift_never_blocks_an_unrelated_save() {
        // a save republishes the process-wide ontology slot; taken before the sources lock, as elsewhere
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            let s = sqlite_source("crm", None);
            record_snapshot(&k, &s, &crm()).unwrap();
            let first = save(&k, &shop(), None).expect("saved");
            // the source drops orders.total, which the saved mapping reads
            let mut drifted = crm();
            drifted.containers[1].fields.retain(|f| f.name != "total");
            record_snapshot(&k, &s, &drifted).unwrap();
            let mut edited = shop();
            edited.metrics[0].name = "Turnover".into();
            let out =
                save(&k, &edited, first["version"].as_u64()).expect("an unrelated edit saves");
            assert!(warnings(&out).contains("ONT-MAP-002"), "{out}");
            // but a changed mapping is checked in full
            let mut remapped = edited.clone();
            remapped.mappings[1]
                .property_map
                .insert("discount".into(), "amount".into());
            let err = save(&k, &remapped, out["version"].as_u64()).expect_err("refused");
            assert!(err.contains("ONT-MAP-002"), "{err}");
        });
    }

    #[test]
    fn a_hidden_property_never_refuses_a_save() {
        // a save republishes the process-wide ontology slot; taken before the sources lock, as elsewhere
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        hide(&k, "Order", &["amount"]);
        let out = with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            save(&k, &shop(), None)
        })
        .expect("saved");
        assert!(warnings(&out).contains("ONT-SEC-002"), "{out}");
    }

    // ---- validate_ontology ----

    /// As an admin, unless the call names its caller.
    fn validate(k: &Kernel, mut args: serde_json::Value) -> Result<serde_json::Value, String> {
        if args.get("roles").is_none() {
            args["subject"] = json!("alice");
            args["roles"] = json!(["admin"]);
        }
        crate::tools::tool_validate_ontology(k, &args)
    }

    fn codes(out: &serde_json::Value) -> Vec<(String, String, Option<u64>)> {
        out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .map(|d| {
                (
                    d["code"].as_str().unwrap().to_string(),
                    d["section"].as_str().unwrap().to_string(),
                    d["item"].as_u64(),
                )
            })
            .collect()
    }

    #[test]
    fn validate_reports_the_active_ontologys_findings_types_and_lineage() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            // nothing active yet
            let none = validate(&k, json!({})).expect("validated");
            assert_eq!(none["active"], serde_json::Value::Null, "{none}");
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            save(&k, &shop(), None).expect("saved");
            let out = validate(&k, json!({"metric": "revenue"})).expect("validated");
            assert_eq!(out["valid"], true, "{out}");
            assert_eq!(codes(&out), vec![]);
            let t = &out["metric_types"]["revenue"];
            assert_eq!(t["kind"], "int", "{out}");
            // amount is nullable in the fixture, and a sum of it is too
            assert_eq!(t["nullable"], true, "{out}");
            assert_eq!(
                out["lineage"],
                json!({"metric": "revenue", "properties": [["Order", "amount"]], "metrics": []})
            );
            // an unknown metric has no lineage, and says so
            let err = validate(&k, json!({"metric": "nope"})).expect_err("unknown metric");
            assert!(err.contains("nope") || err.contains("metric"), "{err}");
        });
    }

    #[test]
    fn validate_checks_a_draft_without_saving_it() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            let before = k.journal_head().unwrap();
            let mut def = shop();
            def.mappings.push(mapping("invoices", "Order", &[]));
            // a type error too: text plus a number
            def.metrics[0].expression = MetricExpr::Agg {
                func: AggFunc::Sum,
                arg: Box::new(MetricExpr::Arith {
                    op: aikoql_kernel::knowledge::metric::ArithOp::Add,
                    left: Box::new(MetricExpr::Literal {
                        value: aikoql_kernel::knowledge::metric::Literal::Text(
                            "CANARY-a17e".into(),
                        ),
                        unit: None,
                        currency: None,
                    }),
                    right: Box::new(MetricExpr::Property {
                        class: "Order".into(),
                        property: "amount".into(),
                    }),
                }),
                filter: None,
            };
            let out = validate(&k, json!({"definition": def_json(&def)})).expect("validated");
            assert_eq!(out["valid"], false, "{out}");
            let found = codes(&out);
            assert!(
                found.contains(&("ONT-MAP-001".into(), "mappings".into(), Some(2))),
                "{found:?}"
            );
            assert!(
                found
                    .iter()
                    .any(|(c, s, i)| c.starts_with("ONT-TYPE-") && s == "metrics" && *i == Some(0)),
                "{found:?}"
            );
            let d = &out["diagnostics"][0];
            for key in ["severity", "remediation", "message"] {
                assert!(d[key].is_string(), "{key}: {d}");
            }
            assert!(!out.to_string().contains("CANARY-a17e"), "{out}");
            assert_eq!(k.journal_head().unwrap(), before, "nothing was written");
            // a draft that does not decode is refused with its code
            let mut raw = def_json(&shop());
            raw["metrics"][0]["surprise"] = json!(1);
            let err = validate(&k, json!({"definition": raw})).expect_err("refused");
            assert!(err.contains("ONT-STRUCT-003"), "{err}");
        });
    }

    #[test]
    fn validate_is_a_registered_tool() {
        let list = crate::tool_registry::tools_list();
        let tool = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "validate_ontology")
            .expect("listed");
        for key in ["definition", "metric"] {
            assert!(
                tool["inputSchema"]["properties"][key].is_object(),
                "{key}: {tool}"
            );
        }
    }

    fn counter(text: &str, line: &str) -> u64 {
        text.lines()
            .find_map(|l| l.strip_prefix(line))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| panic!("no {line} in {text}"))
    }

    #[test]
    fn checks_and_refusals_are_counted() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let errors = "aikoql_ontology_findings_total{severity=\"error\"} ";
        let warnings = "aikoql_ontology_findings_total{severity=\"warning\"} ";
        let refused = "aikoql_ontology_saves_refused_total ";
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            let before = crate::observability::prometheus_ontology_metrics();
            let mut bad = shop();
            bad.mappings.push(mapping("invoices", "Order", &[]));
            validate(&k, json!({"definition": def_json(&bad)})).unwrap();
            save(&k, &bad, None).expect_err("refused");
            let mut warned = shop();
            warned.mappings.push(MappingEntry {
                source: "postgres".into(),
                ..mapping("invoices", "Order", &[])
            });
            validate(&k, json!({"definition": def_json(&warned)})).unwrap();
            let after = crate::observability::prometheus_ontology_metrics();
            // other tests run alongside: the counters only ever grow by at least this run's share
            assert!(
                counter(&after, errors) > counter(&before, errors),
                "{after}"
            );
            assert!(
                counter(&after, warnings) > counter(&before, warnings),
                "{after}"
            );
            assert!(
                counter(&after, refused) > counter(&before, refused),
                "{after}"
            );
            assert!(
                !after.contains("invoices") && !after.contains("Order"),
                "{after}"
            );
        });
    }

    #[test]
    fn only_an_admin_learns_what_a_recorded_schema_holds() {
        // source schemas are admin data: anyone else cannot tell a present container or column
        // from a missing one, nor whether the source was discovered
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let viewer = Subject::with_roles("bob", &["viewer"]);
        with_test_sources(vec![sqlite_source("crm", None)], vec![], || {
            record_snapshot(&k, &sqlite_source("crm", None), &crm()).unwrap();
            let mut present = shop();
            present.mappings.truncate(1);
            let mut missing = present.clone();
            missing.mappings[0].physical_type = "invoices".into();
            let mut column = present.clone();
            column.mappings[0]
                .property_map
                .insert("ssn".into(), "email".into());
            for def in [&present, &missing, &column] {
                assert_eq!(
                    found(&check(&k, &viewer, None, def).unwrap()),
                    vec![at("ONT-MAP-003", 0)]
                );
                let out = validate(
                    &k,
                    json!({"definition": def_json(def), "subject": "bob", "roles": ["viewer"]}),
                )
                .unwrap();
                assert_eq!(
                    codes(&out),
                    vec![("ONT-MAP-003".into(), "mappings".into(), Some(0))]
                );
            }
        });
    }

    // ---- drift ----

    fn proposals(
        k: &Kernel,
        tenant: Option<&str>,
    ) -> Vec<aikoql_kernel::knowledge::proposal::ProposalDef> {
        use aikoql_kernel::knowledge::proposal::{ProposalDef, PROPOSAL_TYPE};
        k.scan_by_type(&admin(tenant), PROPOSAL_TYPE)
            .unwrap()
            .iter()
            .filter(|ko| ko.metadata.tenant.as_deref() == tenant)
            .map(|ko| ProposalDef::from_property_map(&ko.properties).unwrap())
            .collect()
    }

    fn candidate(p: &aikoql_kernel::knowledge::proposal::ProposalDef, key: &str) -> Option<String> {
        match &p.candidate {
            Value::Map(m) => match m.get(key) {
                Some(Value::Text(t)) => Some(t.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    fn governed(k: &Kernel) -> Vec<usize> {
        use aikoql_kernel::knowledge::governance::{DECISION_TYPE, IMPACT_TYPE};
        use aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE;
        [ONTOLOGY_TYPE, IMPACT_TYPE, DECISION_TYPE]
            .iter()
            .map(|t| k.scan_by_type(&admin(None), t).unwrap().len())
            .collect()
    }

    fn record_drift(k: &Kernel, tenant: Option<&str>) -> serde_json::Value {
        let ctx = aikoql_kernel::KnowledgeContext::new(admin(tenant));
        crate::sources::proposals::record_drift(k, &ctx, tenant).expect("drift recorded")
    }

    fn without(meta: &ConnectorMetadata, container: &str, column: &str) -> ConnectorMetadata {
        let mut m = meta.clone();
        for c in m.containers.iter_mut().filter(|c| c.name == container) {
            c.fields.retain(|f| f.name != column);
        }
        m
    }

    /// A source drops a column a published mapping reads: one change proposal records it, the
    /// published ontology is untouched, and discovering again records nothing new.
    #[test]
    fn drift_of_a_mapped_column_becomes_one_change_proposal() {
        use aikoql_kernel::knowledge::proposal::{CompatibilityImpact, ProposalKind};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let s = sqlite_source("crm", None);
        with_test_sources(vec![s.clone()], vec![], || {
            record_snapshot(&k, &s, &crm()).unwrap();
            let saved = save(&k, &shop(), None).expect("saved");
            assert_eq!(
                record_drift(&k, None)["proposals"],
                0,
                "nothing drifted yet"
            );
            let before = governed(&k);
            record_snapshot(&k, &s, &without(&crm(), "orders", "total")).unwrap();
            let out = record_drift(&k, None);
            assert_eq!(out["proposals"], 1, "{out}");
            let found = proposals(&k, None);
            assert_eq!(found.len(), 1, "{found:?}");
            let p = &found[0];
            assert_eq!(p.kind, ProposalKind::Mapping);
            assert_eq!(p.impact, CompatibilityImpact::ConflictsWithPublished);
            assert_eq!(p.warnings, vec!["ONT-MAP-002".to_string()]);
            assert_eq!(p.namespace, "shop");
            assert_eq!(candidate(p, "drift").as_deref(), Some("field_removed"));
            assert_eq!(candidate(p, "container").as_deref(), Some("orders"));
            assert_eq!(candidate(p, "field").as_deref(), Some("total"));
            assert_eq!(candidate(p, "class").as_deref(), Some("Order"));
            assert!(
                p.source_refs.iter().any(|r| r.source == "crm"
                    && r.container.as_deref() == Some("orders")
                    && r.snapshot.is_some()),
                "{:?}",
                p.source_refs
            );
            assert_eq!(governed(&k), before, "drift never publishes");
            let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
            assert_eq!(Some(head.version), saved["version"].as_u64());
            // again: the same drift is already recorded
            let again = record_drift(&k, None);
            assert_eq!(again["written"], 0, "{again}");
            assert_eq!(proposals(&k, None).len(), 1);
            // a whole container gone is its own proposal
            let mut gone = without(&crm(), "orders", "total");
            gone.containers.retain(|c| c.name != "customers");
            record_snapshot(&k, &s, &gone).unwrap();
            record_drift(&k, None);
            let removed: Vec<_> = proposals(&k, None)
                .into_iter()
                .filter(|p| candidate(p, "drift").as_deref() == Some("container_removed"))
                .collect();
            assert_eq!(removed.len(), 1);
            assert_eq!(
                candidate(&removed[0], "container").as_deref(),
                Some("customers")
            );
            assert_eq!(removed[0].warnings, vec!["ONT-MAP-001".to_string()]);
        });
    }

    /// Only what a mapping reads is drift: an unmapped column leaving, or a column changing type,
    /// proposes nothing.
    #[test]
    fn unmapped_drift_proposes_nothing() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let s = sqlite_source("crm", None);
        with_test_sources(vec![s.clone()], vec![], || {
            record_snapshot(&k, &s, &crm()).unwrap();
            save(&k, &shop(), None).expect("saved");
            let mut m = without(&crm(), "orders", "id");
            m.containers[0].fields[1].data_type = "blob".into();
            record_snapshot(&k, &s, &m).unwrap();
            assert_eq!(record_drift(&k, None)["proposals"], 0);
            assert!(proposals(&k, None).is_empty());
        });
    }

    /// A schema cut short says nothing about what it did not list: no proposal, and the reply says
    /// the mappings could not all be checked.
    #[test]
    fn a_truncated_schema_is_unknown_not_drift() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let s = sqlite_source("crm", None);
        with_test_sources(vec![s.clone()], vec![], || {
            record_snapshot(&k, &s, &crm()).unwrap();
            save(&k, &shop(), None).expect("saved");
            let mut cut = crm();
            cut.truncated = true;
            cut.containers.retain(|c| c.name != "orders");
            record_snapshot(&k, &s, &cut).unwrap();
            let out = record_drift(&k, None);
            assert_eq!(out["proposals"], 0, "{out}");
            assert!(out["warnings"].to_string().contains("ONT-MAP-003"), "{out}");
            assert!(proposals(&k, None).is_empty());
        });
    }

    /// One tenant's drift is checked against its own published ontology only, and its proposals
    /// are its own.
    #[test]
    fn drift_stays_in_its_tenant() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let (acme, globex) = (
            sqlite_source("crm", Some("acme")),
            sqlite_source("crm2", Some("globex")),
        );
        with_test_sources(vec![acme.clone(), globex.clone()], vec![], || {
            record_snapshot(&k, &acme, &crm()).unwrap();
            let mut args = json!({"definition": def_json(&shop()), "subject": "alice", "roles": ["admin"], "tenant": "acme"});
            crate::tools::tool_save_ontology(&k, &args).expect("saved in acme");
            // globex's copy lacks orders.total; globex has no published ontology
            record_snapshot(&k, &globex, &without(&crm(), "orders", "total")).unwrap();
            assert_eq!(record_drift(&k, Some("globex"))["proposals"], 0);
            assert_eq!(record_drift(&k, Some("acme"))["proposals"], 0);
            record_snapshot(&k, &acme, &without(&crm(), "orders", "total")).unwrap();
            assert_eq!(record_drift(&k, Some("acme"))["proposals"], 1);
            assert!(proposals(&k, Some("globex")).is_empty());
            let p = aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE;
            let ids: Vec<_> = k
                .scan_by_type(&admin(Some("acme")), p)
                .unwrap()
                .into_iter()
                .filter(|ko| ko.metadata.tenant.as_deref() == Some("acme"))
                .map(|ko| ko.koid)
                .collect();
            assert_eq!(ids.len(), 1);
            let eve = Subject::with_roles("eve", &["admin"]).in_tenant("globex");
            assert!(
                k.get(eve, &ids[0]).is_err(),
                "another tenant read the proposal"
            );
            args["tenant"] = json!("globex");
        });
    }

    /// A drift proposal is reviewed like any other.
    #[test]
    fn a_drift_proposal_is_reviewed() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let s = sqlite_source("crm", None);
        with_test_sources(vec![s.clone()], vec![], || {
            record_snapshot(&k, &s, &crm()).unwrap();
            save(&k, &shop(), None).expect("saved");
            record_snapshot(&k, &s, &without(&crm(), "customers", "email")).unwrap();
            record_drift(&k, None);
            let id = k
                .scan_by_type(
                    &admin(None),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap()[0]
                .koid;
            let review = |who: Subject, kind| {
                k.review(Review {
                    context: who.into(),
                    target: id,
                    kind,
                    rationale: None,
                    evidence: vec![],
                })
                .map(|r| r.state)
            };
            assert_eq!(
                review(admin(None), ReviewKind::RequestReview).unwrap(),
                "review_required"
            );
            let before = governed(&k);
            let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
            let bob = Subject::with_roles("bob", &["ontology-reviewer"]);
            assert_eq!(review(bob, ReviewKind::Approve).unwrap(), "approved");
            // an approved mapping proposal is recorded, never published: no version, impact or
            // publication decision follows from it
            let (after, _) = crate::http::active_ontology_for(&k, None).unwrap();
            assert_eq!(
                (after.version, &after.properties),
                (head.version, &head.properties)
            );
            let now = governed(&k);
            assert_eq!((now[0], now[1]), (before[0], before[1]));
        });
    }

    /// Seeded: random drops, retypes and additions against the fixed published mappings. What
    /// drift finds is exactly the mapped containers and columns that are gone.
    #[test]
    fn drift_finds_exactly_what_is_gone() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let s = sqlite_source("crm", None);
        let def = shop();
        let mut seed = 0x000d_21f7_u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        with_test_sources(vec![s.clone()], vec![], || {
            for round in 0..200 {
                let mut m = crm();
                m.containers.retain(|_| next(6) != 0);
                for c in &mut m.containers {
                    c.fields.retain(|_| next(3) != 0);
                    for f in &mut c.fields {
                        if next(4) == 0 {
                            f.data_type = "blob".into();
                        }
                    }
                    if next(2) == 0 {
                        c.fields.push(field(&format!("extra_{round}"), false));
                    }
                }
                let mut expected = std::collections::BTreeSet::new();
                for mp in &def.mappings {
                    match m.containers.iter().find(|c| c.name == mp.physical_type) {
                        None => {
                            expected.insert((mp.physical_type.clone(), None));
                        }
                        Some(c) => {
                            for col in mp.property_map.keys() {
                                if !c.fields.iter().any(|f| &f.name == col) {
                                    expected.insert((mp.physical_type.clone(), Some(col.clone())));
                                }
                            }
                        }
                    }
                }
                record_snapshot(&k, &s, &m).unwrap();
                let d = drift(&k, None, &def).unwrap();
                let got: std::collections::BTreeSet<_> = d
                    .gone
                    .iter()
                    .map(|g| (g.container.clone(), g.field.clone()))
                    .collect();
                assert_eq!(got, expected, "round {round}: {m:?}");
                assert!(!d.unknown, "round {round}");
                for g in &d.gone {
                    let code = if g.field.is_some() {
                        "ONT-MAP-002"
                    } else {
                        "ONT-MAP-001"
                    };
                    assert_eq!(g.code, code, "round {round}");
                }
            }
        });
    }

    #[test]
    fn p12_source_drift_preview_is_read_only_and_reports_impacts_and_inbound_links() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let crm_s = sqlite_source("crm", None);
        let shop_s = sqlite_source("shop", None);
        let mut def = OntologyDef {
            namespace: "drift_test".into(),
            version: "1".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Customer".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Customer".into(),
                properties: vec!["id".into(), "email".into()],
                ..Default::default()
            },
        );
        def.classes.insert(
            "Order".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Order".into(),
                properties: vec!["id".into(), "customer_id".into()],
                ..Default::default()
            },
        );
        for (p, t) in [("id", "Text"), ("email", "Text"), ("customer_id", "Text")] {
            def.property_defs.insert(
                p.into(),
                aikoql_kernel::knowledge::ontology::PropertyDef {
                    name: p.into(),
                    value_type: t.into(),
                    ..Default::default()
                },
            );
        }
        def.insert_relationship(aikoql_kernel::knowledge::ontology::RelDef {
            name: "ordered_by".into(),
            domain: Some("Order".into()),
            range: Some("Customer".into()),
            cardinality: Some(Cardinality::ManyToOne),
            max_count: Some(1),
            dangling_policy: None,
            extra: Default::default(),
        });
        def.mappings.push(MappingEntry {
            source: "crm".into(),
            physical_type: "crm:customers".into(),
            class: "Customer".into(),
            identity: vec!["id".into()],
            property_map: [("id".into(), "id".into()), ("email".into(), "email".into())].into(),
            ..Default::default()
        });
        def.mappings.push(MappingEntry {
            source: "shop".into(),
            physical_type: "shop:orders".into(),
            class: "Order".into(),
            identity: vec!["id".into()],
            property_map: [
                ("id".into(), "id".into()),
                ("customer_id".into(), "customer_id".into()),
            ]
            .into(),
            links: vec![aikoql_kernel::knowledge::ontology::LinkDef {
                name: "ordered_by".into(),
                column: "customer_id".into(),
                target_source: "crm".into(),
                target_type: "crm:customers".into(),
                target_column: "id".into(),
                dangling_policy: None,
                extra: Default::default(),
            }],
            ..Default::default()
        });
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        k.publish_ontology(aikoql_kernel::knowledge::governance::Publication::direct(
            admin,
            None,
            0,
            aikoql_kernel::Metadata {
                type_name: "aikoql:ontology".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["manual".into()],
            },
            def.to_property_map(),
        ))
        .unwrap();

        with_test_sources(vec![crm_s.clone(), shop_s.clone()], vec![], || {
            // Snapshot of crm where `id` lost uniqueness and `email` was dropped, plus a new `phone` column.
            let mut crm_meta = crm();
            crm_meta.containers = vec![ContainerInfo {
                name: "customers".into(),
                kind: Some("table".into()),
                fields: vec![field("id", false), field("phone", false)],
                unique_groups: vec![],
                ..Default::default()
            }];
            record_snapshot(&k, &crm_s, &crm_meta).unwrap();
            let shop_meta = ConnectorMetadata {
                containers: vec![ContainerInfo {
                    name: "orders".into(),
                    kind: Some("table".into()),
                    fields: vec![field("id", true), field("customer_id", false)],
                    unique_groups: vec![vec!["id".into()]],
                    ..Default::default()
                }],
                truncated: false,
                ..crm()
            };
            record_snapshot(&k, &shop_s, &shop_meta).unwrap();

            let head_before = k.journal_head().unwrap().0;
            let out = tool_source_drift_preview(&k, &crate::json!({"source": "crm"})).unwrap();
            assert_eq!(
                k.journal_head().unwrap().0,
                head_before,
                "drift preview must be read-only"
            );
            assert_eq!(out["has_drift"], crate::json!(true));
            assert!(out["removed_columns"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["column"] == "email"));
            assert!(out["added_columns"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["column"] == "phone"));
            assert!(out["uniqueness_drift"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["code"] == "ONT-REL-005" && u["link"] == "ordered_by"));
        });
    }

    #[test]
    fn red_team_drift_preview_respects_truncated_and_checks_inbound_one_to_one() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let crm_s = sqlite_source("crm", None);
        let shop_s = sqlite_source("shop", None);
        let mut def = OntologyDef {
            namespace: "rt_drift".into(),
            version: "1".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Customer".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Customer".into(),
                properties: vec!["id".into(), "email".into()],
                ..Default::default()
            },
        );
        def.classes.insert(
            "Profile".into(),
            aikoql_kernel::knowledge::ontology::ClassDef {
                name: "Profile".into(),
                properties: vec!["id".into(), "customer_id".into()],
                ..Default::default()
            },
        );
        for p in ["id", "email", "customer_id"] {
            def.property_defs.insert(
                p.into(),
                aikoql_kernel::knowledge::ontology::PropertyDef {
                    name: p.into(),
                    value_type: "Text".into(),
                    ..Default::default()
                },
            );
        }
        def.insert_relationship(aikoql_kernel::knowledge::ontology::RelDef {
            name: "profile_of".into(),
            domain: Some("Profile".into()),
            range: Some("Customer".into()),
            cardinality: Some(Cardinality::OneToOne),
            max_count: Some(1),
            dangling_policy: None,
            extra: Default::default(),
        });
        def.mappings.push(MappingEntry {
            source: "crm".into(),
            physical_type: "crm:customers".into(),
            class: "Customer".into(),
            identity: vec!["id".into()],
            property_map: [("id".into(), "id".into()), ("email".into(), "email".into())].into(),
            ..Default::default()
        });
        def.mappings.push(MappingEntry {
            source: "shop".into(),
            physical_type: "shop:profiles".into(),
            class: "Profile".into(),
            identity: vec!["id".into()],
            property_map: [
                ("id".into(), "id".into()),
                ("customer_id".into(), "customer_id".into()),
            ]
            .into(),
            links: vec![aikoql_kernel::knowledge::ontology::LinkDef {
                name: "profile_of".into(),
                column: "customer_id".into(),
                target_source: "crm".into(),
                target_type: "crm:customers".into(),
                target_column: "id".into(),
                dangling_policy: None,
                extra: Default::default(),
            }],
            ..Default::default()
        });
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        k.publish_ontology(aikoql_kernel::knowledge::governance::Publication::direct(
            admin,
            None,
            0,
            aikoql_kernel::Metadata {
                type_name: "aikoql:ontology".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["manual".into()],
            },
            def.to_property_map(),
        ))
        .unwrap();

        with_test_sources(vec![crm_s.clone(), shop_s.clone()], vec![], || {
            let crm_meta = ConnectorMetadata {
                containers: vec![ContainerInfo {
                    name: "customers".into(),
                    kind: Some("table".into()),
                    fields: vec![field("id", true)],
                    fields_truncated: true,
                    unique_groups: vec![vec!["id".into()]],
                    ..Default::default()
                }],
                truncated: false,
                ..crm()
            };
            record_snapshot(&k, &crm_s, &crm_meta).unwrap();
            let shop_meta = ConnectorMetadata {
                containers: vec![ContainerInfo {
                    name: "profiles".into(),
                    kind: Some("table".into()),
                    fields: vec![field("id", true), field("customer_id", false)],
                    unique_groups: vec![vec!["id".into()]],
                    ..Default::default()
                }],
                truncated: false,
                ..crm()
            };
            record_snapshot(&k, &shop_s, &shop_meta).unwrap();
            let out = tool_source_drift_preview(&k, &crate::json!({"source": "crm"})).unwrap();
            assert_eq!(out["unknown"], crate::json!(true));
            assert!(
                out["removed_columns"].as_array().unwrap().is_empty(),
                "truncated fields must not report false ONT-MAP-002: {out}"
            );
            assert!(
                out["uniqueness_drift"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|u| u["code"] == "ONT-REL-005" && u["direction"] == "inbound"),
                "expected inbound 1:1 source uniqueness drift: {out}"
            );
        });
    }
}
