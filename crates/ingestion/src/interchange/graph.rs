//! JSON-LD and Turtle export of the declared ontology graph subset.

use super::{
    bounded_json, bounded_source_digest, check_stored_ontology_budget, Disposition, Error,
    ErrorKind, Format, LossEntry, LossReport, LosslessPropertyMap,
};
use aikoql_kernel::knowledge::kom::{PropertyMap, Value as KernelValue};
use aikoql_kernel::knowledge::ontology::OntologyDef;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const RDFS_COMMENT: &str = "http://www.w3.org/2000/01/rdf-schema#comment";
const RDFS_SUBCLASS: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const OWL_ONTOLOGY: &str = "http://www.w3.org/2002/07/owl#Ontology";
const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
const OWL_DATA_PROPERTY: &str = "http://www.w3.org/2002/07/owl#DatatypeProperty";
const OWL_OBJECT_PROPERTY: &str = "http://www.w3.org/2002/07/owl#ObjectProperty";
const OWL_FUNCTIONAL_PROPERTY: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
const OWL_VERSION_INFO: &str = "http://www.w3.org/2002/07/owl#versionInfo";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const SKOS_IN_SCHEME: &str = "http://www.w3.org/2004/02/skos/core#inScheme";
const UC_TABLE: &str = "https://unitycatalog.io/ns/knowledge#Table";
const UC_FULL_NAME: &str = "https://unitycatalog.io/ns/knowledge#fullName";
const UC_MAPS_TO: &str = "https://unitycatalog.io/ns/knowledge#mapsTo";

fn xsd_for_value_type(value_type: &str) -> Option<&'static str> {
    match value_type {
        "Text" => Some("http://www.w3.org/2001/XMLSchema#string"),
        "Bool" => Some("http://www.w3.org/2001/XMLSchema#boolean"),
        "Int" => Some("http://www.w3.org/2001/XMLSchema#integer"),
        "Float" => Some("http://www.w3.org/2001/XMLSchema#double"),
        "Date" => Some("http://www.w3.org/2001/XMLSchema#date"),
        "Timestamp" => Some("http://www.w3.org/2001/XMLSchema#dateTime"),
        _ => None,
    }
}
const AIKOQL_DECLARED_ON: &str = "urn:aikoql:vocab:declaredOn";
const AIKOQL_DOMAIN: &str = "urn:aikoql:vocab:declaredDomain";
const AIKOQL_RANGE: &str = "urn:aikoql:vocab:declaredRange";
const AIKOQL_HAS_DECLARATION: &str = "urn:aikoql:vocab:hasDeclaration";
const AIKOQL_DECLARATION: &str = "urn:aikoql:vocab:Declaration";
const AIKOQL_RAW_DEFINITION: &str = "urn:aikoql:vocab:rawDefinition";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Object {
    Iri(String),
    Literal(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Triple {
    subject: String,
    predicate: &'static str,
    object: Object,
}

fn hex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for byte in s.as_bytes() {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").expect("writing to String cannot fail");
    }
    out
}

fn root_iri(namespace: &str) -> String {
    format!("urn:aikoql:ontology:{}", hex(namespace))
}

fn class_iri(root: &str, name: &str) -> String {
    format!("{root}:class:{}", hex(name))
}

fn property_iri(root: &str, name: &str) -> String {
    format!("{root}:property:{}", hex(name))
}

fn relationship_iri(root: &str, domain: Option<&str>, name: &str) -> String {
    format!(
        "{root}:relationship:{}:{}",
        hex(domain.unwrap_or("")),
        hex(name)
    )
}

fn iri(triples: &mut BTreeSet<Triple>, subject: &str, predicate: &'static str, object: String) {
    triples.insert(Triple {
        subject: subject.into(),
        predicate,
        object: Object::Iri(object),
    });
}

fn literal(triples: &mut BTreeSet<Triple>, subject: &str, predicate: &'static str, value: &str) {
    triples.insert(Triple {
        subject: subject.into(),
        predicate,
        object: Object::Literal(value.into()),
    });
}

fn loss(path: String, construct: &str, disposition: Disposition, code: &str) -> LossEntry {
    LossEntry {
        path,
        construct: construct.into(),
        disposition,
        portable: disposition == Disposition::Mapped && code == "RDF_OWL_DECLARATION",
        reason_code: code.into(),
        explanation: match disposition {
            Disposition::Mapped => "the declared construct is represented in the graph",
            Disposition::Approximated => "the graph annotation does not enforce AikoQL semantics",
            Disposition::Dropped => "the graph subset has no equivalent construct",
            Disposition::Unsupported => "the graph subset cannot represent this construct",
        }
        .into(),
    }
}

#[derive(Debug)]
pub struct GraphExport {
    pub document: Value,
    pub report: LossReport,
}

#[derive(Debug)]
pub struct GraphFailure {
    pub error: Error,
    pub report: Box<LossReport>,
}

fn jsonld(triples: &BTreeSet<Triple>) -> Value {
    let mut nodes: BTreeMap<&str, serde_json::Map<String, Value>> = BTreeMap::new();
    for triple in triples {
        let node = nodes.entry(&triple.subject).or_insert_with(|| {
            let mut object = serde_json::Map::new();
            object.insert("@id".into(), Value::String(triple.subject.clone()));
            object
        });
        let value = match &triple.object {
            Object::Iri(value) => serde_json::json!({"@id": value}),
            Object::Literal(value) => serde_json::json!({"@value": value}),
        };
        let key = if triple.predicate == RDF_TYPE && matches!(triple.object, Object::Iri(_)) {
            "@type"
        } else {
            triple.predicate
        };
        let values = node.entry(key).or_insert_with(|| Value::Array(Vec::new()));
        if key == "@type" {
            if let Object::Iri(iri) = &triple.object {
                values
                    .as_array_mut()
                    .expect("created array")
                    .push(Value::String(iri.clone()));
            }
        } else {
            values.as_array_mut().expect("created array").push(value);
        }
    }
    serde_json::json!({
        "@context": {},
        "@graph": nodes.into_values().map(Value::Object).collect::<Vec<_>>(),
    })
}

fn turtle(triples: &BTreeSet<Triple>) -> String {
    let mut out = String::new();
    for triple in triples {
        out.push('<');
        out.push_str(&triple.subject);
        out.push_str("> <");
        out.push_str(triple.predicate);
        out.push_str("> ");
        match &triple.object {
            Object::Iri(iri) => {
                out.push('<');
                out.push_str(iri);
                out.push('>');
            }
            Object::Literal(value) => {
                out.push_str(&serde_json::to_string(value).expect("string serializes"));
            }
        }
        out.push_str(" .\n");
    }
    out
}

pub fn export(
    properties: &PropertyMap,
    format: Format,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<GraphExport, GraphFailure> {
    let empty_report = || LossReport {
        format: format.as_wire().into(),
        format_version: "1.1".into(),
        source_digest: String::new(),
        losses: Vec::new(),
    };
    if !matches!(format, Format::JsonLd | Format::RdfTurtle) {
        return Err(GraphFailure {
            error: Error {
                kind: ErrorKind::UnsupportedFormat,
                code: "INTERCHANGE_FORMAT_UNSUPPORTED",
                message: "format has no graph export adapter",
            },
            report: Box::new(empty_report()),
        });
    }
    check_stored_ontology_budget(properties).map_err(|error| GraphFailure {
        error,
        report: Box::new(empty_report()),
    })?;
    let digest =
        bounded_source_digest(&LosslessPropertyMap(properties)).map_err(|error| GraphFailure {
            error,
            report: Box::new(empty_report()),
        })?;
    let def = OntologyDef::from_property_map(properties).map_err(|_| GraphFailure {
        error: Error {
            kind: ErrorKind::Invalid,
            code: "INTERCHANGE_ONTOLOGY_INVALID",
            message: "stored ontology is invalid",
        },
        report: Box::new(empty_report()),
    })?;
    let mut report = LossReport {
        source_digest: digest,
        ..empty_report()
    };
    let root = root_iri(&def.namespace);
    let mut triples = BTreeSet::new();
    iri(&mut triples, &root, RDF_TYPE, OWL_ONTOLOGY.into());
    literal(&mut triples, &root, OWL_VERSION_INFO, &def.version);
    report.losses.push(loss(
        "/namespace".into(),
        "ontology",
        Disposition::Mapped,
        "RDF_OWL_DECLARATION",
    ));
    report.losses.push(loss(
        "/version".into(),
        "version",
        Disposition::Mapped,
        "RDF_OWL_DECLARATION",
    ));
    for (name, class) in &def.classes {
        let id = class_iri(&root, name);
        iri(&mut triples, &id, RDF_TYPE, OWL_CLASS.into());
        literal(&mut triples, &id, RDFS_LABEL, name);
        if let Some(parent) = &class.parent {
            iri(&mut triples, &id, RDFS_SUBCLASS, class_iri(&root, parent));
        }
        if let Some(description) = &class.description {
            literal(&mut triples, &id, RDFS_COMMENT, description);
        }
        if let Some(domain) = &class.domain {
            let domain_iri = format!("{root}:domain:{}", hex(domain));
            iri(&mut triples, &id, SKOS_IN_SCHEME, domain_iri.clone());
            literal(&mut triples, &domain_iri, RDFS_LABEL, domain);
        }
        if class.classification.is_some() || class.sensitivity.is_some() {
            report.losses.push(loss(
                format!("/classes/{name}/governance"),
                "class_governance",
                Disposition::Dropped,
                "GRAPH_GOVERNANCE_UNSUPPORTED",
            ));
        }
        for property in &class.properties {
            iri(
                &mut triples,
                &property_iri(&root, property),
                AIKOQL_DECLARED_ON,
                id.clone(),
            );
            report.losses.push(loss(
                format!("/classes/{name}/properties/{property}"),
                "class_property",
                Disposition::Approximated,
                "AIKOQL_GRAPH_ANNOTATION",
            ));
        }
        report.losses.push(loss(
            format!("/classes/{name}"),
            "class",
            Disposition::Mapped,
            "RDF_OWL_DECLARATION",
        ));
        for (key, _) in class.extra.iter() {
            report.losses.push(loss(
                format!("/classes/{name}/extra/{key}"),
                "extension",
                Disposition::Dropped,
                "GRAPH_EXTENSION_UNSUPPORTED",
            ));
        }
    }
    for (name, property) in &def.property_defs {
        let id = property_iri(&root, name);
        iri(&mut triples, &id, RDF_TYPE, OWL_DATA_PROPERTY.into());
        literal(&mut triples, &id, RDFS_LABEL, name);
        report.losses.push(loss(
            format!("/property_defs/{name}"),
            "property",
            Disposition::Mapped,
            "RDF_OWL_DECLARATION",
        ));
        let xsd_mapped = xsd_for_value_type(&property.value_type);
        if let Some(xsd_iri) = xsd_mapped {
            iri(&mut triples, &id, RDFS_RANGE, xsd_iri.into());
        }
        let has_extra_sem = (!property.value_type.is_empty() && xsd_mapped.is_none())
            || property.required
            || property.nullable
            || property.unit.is_some()
            || property.currency.is_some()
            || property.currency_property.is_some()
            || property.decimal.is_some()
            || property.classification.is_some()
            || property.sensitivity.is_some();
        if has_extra_sem {
            report.losses.push(loss(
                format!("/property_defs/{name}/semantics"),
                "property_semantics",
                Disposition::Dropped,
                "GRAPH_PROPERTY_SEMANTICS_UNSUPPORTED",
            ));
        }
        for (key, _) in property.extra.iter() {
            report.losses.push(loss(
                format!("/property_defs/{name}/extra/{key}"),
                "extension",
                Disposition::Dropped,
                "GRAPH_EXTENSION_UNSUPPORTED",
            ));
        }
    }
    for (index, rel) in def.relationships.values().enumerate() {
        let id = relationship_iri(&root, rel.domain.as_deref(), &rel.name);
        iri(&mut triples, &id, RDF_TYPE, OWL_OBJECT_PROPERTY.into());
        literal(&mut triples, &id, RDFS_LABEL, &rel.name);
        report.losses.push(loss(
            format!("/relationships/{index}"),
            "relationship",
            Disposition::Mapped,
            "RDF_OWL_DECLARATION",
        ));
        if let Some(domain) = &rel.domain {
            iri(&mut triples, &id, AIKOQL_DOMAIN, class_iri(&root, domain));
            report.losses.push(loss(
                format!("/relationships/{index}/domain"),
                "domain",
                Disposition::Approximated,
                "AIKOQL_GRAPH_ANNOTATION",
            ));
        }
        if let Some(range) = &rel.range {
            iri(&mut triples, &id, AIKOQL_RANGE, class_iri(&root, range));
            report.losses.push(loss(
                format!("/relationships/{index}/range"),
                "range",
                Disposition::Approximated,
                "AIKOQL_GRAPH_ANNOTATION",
            ));
        }
        let functional_mapped = matches!(
            rel.cardinality,
            Some(aikoql_kernel::knowledge::ontology::Cardinality::ManyToOne)
                | Some(aikoql_kernel::knowledge::ontology::Cardinality::OneToOne)
        );
        if functional_mapped {
            iri(&mut triples, &id, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY.into());
        }
        let has_extra_rel_sem = (rel.cardinality.is_some() && !functional_mapped)
            || rel.max_count.is_some()
            || rel.dangling_policy.is_some()
            || !rel.extra.is_empty();
        if has_extra_rel_sem {
            report.losses.push(loss(
                format!("/relationships/{index}/semantics"),
                "relationship_semantics",
                Disposition::Dropped,
                "GRAPH_RELATIONSHIP_SEMANTICS_UNSUPPORTED",
            ));
        }
    }
    for (index, mapping) in def.mappings.iter().enumerate() {
        let table_id = format!("{root}:table:{index}");
        iri(&mut triples, &table_id, RDF_TYPE, UC_TABLE.into());
        literal(
            &mut triples,
            &table_id,
            UC_FULL_NAME,
            &mapping.physical_type,
        );
        iri(
            &mut triples,
            &class_iri(&root, &mapping.class),
            UC_MAPS_TO,
            table_id,
        );
        report.losses.push(loss(
            format!("/mappings/{index}"),
            "mappings",
            Disposition::Approximated,
            "AIKOQL_GRAPH_ANNOTATION",
        ));
    }
    for (section, count) in [
        ("terms", def.terms.len()),
        ("metrics", def.metrics.len()),
        ("dimensions", def.dimensions.len()),
        ("rules", def.rules.len()),
        ("constraints", def.constraints.len()),
        ("crosswalks", def.crosswalks.len()),
    ] {
        for index in 0..count {
            let Some(KernelValue::List(items)) = properties.get(section) else {
                return Err(GraphFailure {
                    error: Error {
                        kind: ErrorKind::Invalid,
                        code: "INTERCHANGE_ONTOLOGY_INVALID",
                        message: "stored ontology section is malformed",
                    },
                    report: Box::new(empty_report()),
                });
            };
            let Some(item) = items.get(index) else {
                return Err(GraphFailure {
                    error: Error {
                        kind: ErrorKind::Invalid,
                        code: "INTERCHANGE_ONTOLOGY_INVALID",
                        message: "stored ontology section is incomplete",
                    },
                    report: Box::new(empty_report()),
                });
            };
            let node = format!("{root}:{section}:{index}");
            let one = PropertyMap::from([("declaration".into(), item.clone())]);
            let raw = bounded_json(&LosslessPropertyMap(&one)).map_err(|error| GraphFailure {
                error,
                report: Box::new(empty_report()),
            })?;
            let raw = String::from_utf8(raw).expect("JSON serializer emits UTF-8");
            iri(&mut triples, &root, AIKOQL_HAS_DECLARATION, node.clone());
            iri(&mut triples, &node, RDF_TYPE, AIKOQL_DECLARATION.into());
            literal(&mut triples, &node, AIKOQL_RAW_DEFINITION, &raw);
            report.losses.push(loss(
                format!("/{section}/{index}"),
                section,
                Disposition::Approximated,
                "AIKOQL_GRAPH_ANNOTATION",
            ));
        }
    }
    if def.origin.is_some() || def.origin_inferred.is_some() || def.schema_version.is_some() {
        report.losses.push(loss(
            "/metadata".into(),
            "ontology_metadata",
            Disposition::Dropped,
            "GRAPH_METADATA_UNSUPPORTED",
        ));
    }
    for (key, _) in def.extra.iter() {
        report.losses.push(loss(
            format!("/extra/{key}"),
            "extension",
            Disposition::Dropped,
            "GRAPH_EXTENSION_UNSUPPORTED",
        ));
    }
    report.sort();
    if let Err(error) = bounded_json(&report) {
        return Err(GraphFailure {
            error,
            report: Box::new(empty_report()),
        });
    }
    if let Err(error) = report.check(allow_approximation, allow_drop) {
        return Err(GraphFailure {
            error,
            report: Box::new(report),
        });
    }
    let document = match format {
        Format::JsonLd => jsonld(&triples),
        Format::RdfTurtle => Value::String(turtle(&triples)),
        _ => unreachable!("graph formats checked above"),
    };
    if let Err(error) = bounded_json(&document) {
        return Err(GraphFailure {
            error,
            report: Box::new(report),
        });
    }
    Ok(GraphExport { document, report })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::knowledge::definitions::{
        Aggregation, DefinitionStatus, MetricDef, OnEmpty, SemanticRef, TermDef,
    };
    use aikoql_kernel::knowledge::metric::{AggFunc, MetricExpr};
    use aikoql_kernel::knowledge::ontology::{ClassDef, OntologyDef, PropertyDef, RelDef};
    use oxrdfio::{JsonLdProfileSet, RdfFormat, RdfParser};

    #[test]
    fn jsonld_and_turtle_parse_to_the_same_graph() {
        let mut def = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..OntologyDef::default()
        };
        def.classes.insert(
            "Order".into(),
            ClassDef {
                name: "Order".into(),
                properties: vec!["id".into()],
                description: Some("A \"quoted\" order\\nwith a slash \\\\ and tab\\t".into()),
                ..ClassDef::default()
            },
        );
        def.property_defs.insert(
            "id".into(),
            PropertyDef {
                name: "id".into(),
                value_type: "Int".into(),
                ..PropertyDef::default()
            },
        );
        def.terms.push(TermDef {
            id: "order_term".into(),
            label: "Order".into(),
            aliases: Vec::new(),
            description: Some("domain word".into()),
            refers_to: SemanticRef::Class("Order".into()),
            locale: None,
            domain: None,
            evidence_refs: vec!["source-a".into()],
            status: DefinitionStatus::Approved,
        });
        def.metrics.push(MetricDef {
            id: "orders".into(),
            name: "orders".into(),
            aliases: Vec::new(),
            description: None,
            expression: MetricExpr::Agg {
                func: AggFunc::Count,
                arg: Box::new(MetricExpr::Property {
                    class: "Order".into(),
                    property: "id".into(),
                }),
                filter: None,
            },
            grain: vec![SemanticRef::Class("Order".into())],
            dimensions: Vec::new(),
            filters: Vec::new(),
            unit: None,
            aggregation: Some(Aggregation::Additive),
            time: None,
            on_empty: Some(OnEmpty::Zero),
            evidence_refs: vec!["source-a".into()],
            certification: None,
            status: DefinitionStatus::Approved,
        });
        let properties = def.to_property_map();
        let refused = export(&properties, Format::JsonLd, false, false).unwrap_err();
        assert_eq!(refused.error.kind, ErrorKind::LossRefused);
        assert!(refused
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/metrics/0"
                && entry.disposition == Disposition::Approximated));
        let json_export = export(&properties, Format::JsonLd, true, true).unwrap();
        assert!(json_export.report.losses.iter().any(
            |entry| entry.path == "/terms/0" && entry.disposition == Disposition::Approximated
        ));
        assert!(json_export
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/metrics/0"
                && entry.disposition == Disposition::Approximated));
        assert!(json_export
            .document
            .to_string()
            .contains(AIKOQL_RAW_DEFINITION));
        let json = json_export.document.to_string();
        let ttl = export(&properties, Format::RdfTurtle, true, true)
            .unwrap()
            .document
            .as_str()
            .unwrap()
            .to_owned();
        let json_quads: BTreeSet<_> = RdfParser::from_format(RdfFormat::JsonLd {
            profile: JsonLdProfileSet::empty(),
        })
        .for_slice(json.as_bytes())
        .map(|quad| quad.map(|quad| quad.to_string()))
        .collect::<Result<_, _>>()
        .unwrap();
        let turtle_quads: BTreeSet<_> = RdfParser::from_format(RdfFormat::Turtle)
            .for_slice(ttl.as_bytes())
            .map(|quad| quad.map(|quad| quad.to_string()))
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(json_quads, turtle_quads);
        assert!(json_quads.len() >= 4);
        assert!(json_quads.iter().any(|quad| quad.contains(OWL_CLASS)));
        assert!(json_quads.iter().any(|quad| quad.contains("quoted")));
        assert!(!json_quads
            .iter()
            .any(|quad| quad.contains("rdf-schema#domain")));
    }

    #[test]
    fn relationship_iri_tuple_boundaries_do_not_collide() {
        let mut def = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..OntologyDef::default()
        };
        for name in ["ab", "a", "Target"] {
            def.classes.insert(
                name.into(),
                ClassDef {
                    name: name.into(),
                    ..ClassDef::default()
                },
            );
        }
        for (domain, name) in [("ab", "c"), ("a", "bc"), ("a", "c")] {
            def.relationships.insert(
                (name.into(), Some(domain.into())),
                RelDef {
                    name: name.into(),
                    domain: Some(domain.into()),
                    range: Some("Target".into()),
                    ..RelDef::default()
                },
            );
        }
        let out = export(&def.to_property_map(), Format::JsonLd, true, false).unwrap();
        let ids: std::collections::BTreeSet<_> = out.document["@graph"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["@id"].as_str())
            .filter(|id| id.contains(":relationship:"))
            .collect();
        assert_eq!(ids.len(), 3);
    }
}
