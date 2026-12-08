//! Checks of an ontology against what the server knows about its sources and its caller: every
//! mapped container and column exists in the source's recorded schema (mappings), every link names
//! a target that exists there (relationships), and no metric reads a property hidden from the
//! caller (security). A schema that is not recorded, or was cut short, is a warning: what was not
//! seen is unknown, not absent.

use crate::Kernel;
use aikoql_ingestion::{ConnectorMetadata, ContainerInfo};
use aikoql_kernel::knowledge::diagnostics::Diagnostic;
use aikoql_kernel::knowledge::ontology::{Cardinality, MappingEntry};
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
        }
    };
    let mut out = Vec::new();
    for (i, m) in def.mappings.iter().enumerate() {
        // objects written to this server directly: no source schema describes them
        if m.source == "native" {
            continue;
        }
        for code in schemas.mapping_codes(def, m) {
            out.push(diagnostic(code, "mappings").at(i));
        }
    }
    let mut masks: HashMap<String, PropertyMask> = HashMap::new();
    for (i, m) in def.metrics.iter().enumerate() {
        let Some(lineage) = def.lineage(&m.id) else {
            continue;
        };
        for (class, prop) in &lineage.properties {
            if hidden(k, subject, tenant, def, class, prop, &mut masks)? {
                out.push(diagnostic("ONT-SEC-002", "metrics").at(i));
                break;
            }
        }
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
        for src in super::configured()
            .iter()
            .filter(|s| s.tenant.as_deref() == tenant)
        {
            let kind = by_kind.entry(src.kind.as_str()).or_insert(Kind {
                complete: true,
                recorded: Vec::new(),
            });
            match super::store::latest_snapshot(k, src)? {
                Some(meta) => {
                    kind.complete &= !meta.truncated;
                    kind.recorded.push(meta);
                }
                None => kind.complete = false,
            }
        }
        Ok(Schemas { by_kind })
    }

    fn container(&self, kind: &str, name: &str) -> Seen<'_> {
        let Some(k) = self.by_kind.get(kind) else {
            return Seen::Unknown;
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

    /// The codes one mapping earns, once each, in code order.
    fn mapping_codes(&self, def: &OntologyDef, m: &MappingEntry) -> BTreeSet<&'static str> {
        let mut codes = BTreeSet::new();
        match self.container(&m.source, &m.physical_type) {
            Seen::Absent => {
                codes.insert("ONT-MAP-001");
            }
            Seen::Unknown => {
                codes.insert("ONT-MAP-003");
            }
            Seen::Found(found) => {
                let columns = m
                    .property_map
                    .keys()
                    .chain(&m.identity)
                    .chain(m.asserts.iter().map(|a| &a.key_column))
                    .chain(m.asserts.iter().flat_map(|a| a.properties.keys()))
                    .chain(m.links.iter().map(|l| &l.column));
                for c in columns {
                    match Self::has_field(&found, c) {
                        Ok(true) => {}
                        Ok(false) => {
                            codes.insert("ONT-MAP-002");
                        }
                        Err(()) => {
                            codes.insert("ONT-MAP-003");
                        }
                    }
                }
            }
        }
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
                        let one_to_one = def.relationships.values().any(|r| {
                            r.name == l.name && r.cardinality == Some(Cardinality::OneToOne)
                        });
                        if one_to_one && !unique(&found, &l.target_column) {
                            codes.insert("ONT-REL-005");
                        }
                    }
                },
            }
        }
        codes
    }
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

    /// crm: customers(id unique, email), orders(id, customer_id, total).
    fn crm() -> ConnectorMetadata {
        let mut customers = table("customers", &["email"]);
        customers.fields.insert(0, field("id", true));
        ConnectorMetadata {
            connector_type: "sqlite".into(),
            label: "crm".into(),
            containers: vec![customers, table("orders", &["id", "customer_id", "total"])],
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
        let shop_db = ConnectorMetadata {
            containers: vec![table("invoices", &["id"])],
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
        def.mappings[1].links = vec![link("customers", "id")];
        assert_eq!(run(crm_source(), None, &def), vec![]);
        // a unique group or primary key counts as unique too
        let mut keyed = crm();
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
}
