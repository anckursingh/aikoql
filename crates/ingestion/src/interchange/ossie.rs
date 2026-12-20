//! Apache Ossie 0.3.0.dev0 projection pinned to
//! apache/ossie@225f0d1b666db3e32137b899aff8777097f5d960.

use super::{
    bounded_json, bounded_source_digest, check_stored_ontology_budget, Disposition, Error,
    ErrorKind, Format, LossEntry, LossReport, LosslessPropertyMap,
};
use aikoql_kernel::knowledge::definitions::{
    Aggregation, ConstraintCheck, ConstraintSeverity, DefinitionStatus, MetricDef, OnEmpty,
    SemanticRef,
};
use aikoql_kernel::knowledge::kom::PropertyMap;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal, MetricExpr};
use aikoql_kernel::knowledge::ontology::{Cardinality, MappingEntry, OntologyDef};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub use super::ossie_import::{import, Import, ImportFailure};

#[derive(Debug)]
pub struct Export {
    pub document: Value,
    pub report: LossReport,
}

#[derive(Debug)]
pub struct ExportFailure {
    pub error: Error,
    pub report: Box<LossReport>,
}

/// Deterministic YAML serialization of the same pinned Ossie model used by JSON export.
pub fn export_yaml(
    properties: &PropertyMap,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Export, ExportFailure> {
    let mut exported = export(properties, allow_approximation, allow_drop)?;
    let yaml = serde_saphyr::to_string(&exported.document).map_err(|_| ExportFailure {
        error: Error::new(
            ErrorKind::Invalid,
            "INTERCHANGE_OUTPUT_INVALID",
            "Ossie YAML serialization failed",
        ),
        report: Box::new(exported.report.clone()),
    })?;
    if yaml.len() > super::MAX_OUTPUT_BYTES {
        return Err(ExportFailure {
            error: Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_OUTPUT_TOO_LARGE",
                "Ossie YAML exceeds output limit",
            ),
            report: Box::new(exported.report),
        });
    }
    exported.document = Value::String(yaml);
    Ok(exported)
}

fn entry(
    path: String,
    construct: &str,
    disposition: Disposition,
    portable: bool,
    code: &str,
    explanation: &str,
) -> LossEntry {
    LossEntry {
        path,
        construct: construct.into(),
        disposition,
        portable,
        reason_code: code.into(),
        explanation: explanation.into(),
    }
}

fn hex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for byte in s.as_bytes() {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").expect("writing to String cannot fail");
    }
    out
}

fn dataset_name(m: &MappingEntry) -> String {
    format!(
        "aikoql_{}_{}_{}",
        hex(&m.class),
        hex(&m.source),
        hex(&m.physical_type)
    )
}

fn sql_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn datatype(value_type: &str) -> Option<&'static str> {
    match value_type {
        "Text" => Some("String"),
        "Int" => Some("Integer"),
        "Float" => Some("Float"),
        "Bool" => Some("Boolean"),
        "Date" => Some("Date"),
        "DateTime" => Some("Timestamp"),
        "Json" => Some("Json"),
        _ => None,
    }
}

fn simple_metric(
    metric: &MetricDef,
    def: &OntologyDef,
    fields: &BTreeMap<String, BTreeMap<String, String>>,
) -> Option<Value> {
    let MetricExpr::Agg {
        func,
        arg,
        filter: None,
    } = &metric.expression
    else {
        return None;
    };
    let [SemanticRef::Class(class)] = metric.grain.as_slice() else {
        return None;
    };
    if !metric.dimensions.is_empty()
        || !metric.filters.is_empty()
        || metric.unit.is_some()
        || metric.time.is_some()
    {
        return None;
    }
    let (function, aggregation, on_empty) = match func {
        AggFunc::Sum => ("SUM", Aggregation::Additive, OnEmpty::Null),
        AggFunc::Count => ("COUNT", Aggregation::Additive, OnEmpty::Zero),
        AggFunc::CountDistinct => ("COUNT DISTINCT", Aggregation::NonAdditive, OnEmpty::Zero),
        AggFunc::Min => ("MIN", Aggregation::NonAdditive, OnEmpty::Null),
        AggFunc::Max => ("MAX", Aggregation::NonAdditive, OnEmpty::Null),
        AggFunc::Avg => ("AVG", Aggregation::NonAdditive, OnEmpty::Null),
    };
    if metric.aggregation.as_ref() != Some(&aggregation)
        || metric.on_empty.as_ref() != Some(&on_empty)
    {
        return None;
    }
    let mappings: Vec<_> = def
        .mappings
        .iter()
        .filter(|mapping| &mapping.class == class)
        .collect();
    let [mapping] = mappings.as_slice() else {
        return None;
    };
    let dataset = dataset_name(mapping);
    let (rendered, numeric) = render_metric_arg(arg, class, &dataset, def, fields, 0)?;
    if matches!(func, AggFunc::Sum | AggFunc::Avg) && !numeric {
        return None;
    }
    let sql = if *func == AggFunc::CountDistinct {
        format!("COUNT(DISTINCT {rendered})")
    } else {
        format!("{function}({rendered})")
    };
    if sql.len() > 4096 {
        return None;
    }
    let mut result = json!({
        "name": metric.id,
        "expression": {"sql": sql}
    });
    if let Some(description) = &metric.description {
        result["description"] = json!(description);
    }
    Some(result)
}

fn ai_context_terms(
    def: &OntologyDef,
    reference: &SemanticRef,
    report: &mut LossReport,
    represented: &mut BTreeSet<usize>,
) -> Option<Value> {
    let mut synonyms = BTreeSet::new();
    for (index, term) in def.terms.iter().enumerate() {
        if &term.refers_to != reference {
            continue;
        }
        synonyms.insert(term.label.clone());
        synonyms.extend(term.aliases.iter().map(|alias| alias.text.clone()));
        if represented.insert(index) {
            report.losses.push(entry(
                format!("/terms/{index}"), "term", Disposition::Approximated, false,
                "AI_CONTEXT_APPROXIMATION",
                "term label is an Ossie AI synonym; identity and governance remain in the AikoQL extension",
            ));
        }
    }
    (!synonyms.is_empty()).then(|| json!({"synonyms": synonyms.into_iter().collect::<Vec<_>>()}))
}

fn render_metric_arg(
    expr: &MetricExpr,
    class: &str,
    dataset: &str,
    def: &OntologyDef,
    fields: &BTreeMap<String, BTreeMap<String, String>>,
    depth: usize,
) -> Option<(String, bool)> {
    if depth >= 16 {
        return None;
    }
    match expr {
        MetricExpr::Property {
            class: owner,
            property,
        } if owner == class => {
            if !def
                .classes
                .get(class)
                .is_some_and(|class| class.properties.contains(property))
                || !fields
                    .get(dataset)
                    .is_some_and(|fields| fields.contains_key(property))
            {
                return None;
            }
            let numeric = matches!(
                def.property_defs.get(property)?.value_type.as_str(),
                "Int" | "Float"
            );
            Some((
                format!("{}.{}", sql_ident(dataset), sql_ident(property)),
                numeric,
            ))
        }
        MetricExpr::Literal {
            value: Literal::Int(value),
            unit: None,
            currency: None,
        } => Some((value.to_string(), true)),
        MetricExpr::Literal {
            value: Literal::Decimal(value),
            unit: None,
            currency: None,
        } if value.len() <= 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'-' || b == b'.') =>
        {
            Some((value.clone(), true))
        }
        MetricExpr::Arith { op, left, right } => {
            let (left, left_numeric) =
                render_metric_arg(left, class, dataset, def, fields, depth + 1)?;
            let (right, right_numeric) =
                render_metric_arg(right, class, dataset, def, fields, depth + 1)?;
            if !left_numeric || !right_numeric {
                return None;
            }
            let symbol = match op {
                ArithOp::Add => "+",
                ArithOp::Sub => "-",
                ArithOp::Mul => "*",
                ArithOp::Div => "/",
            };
            let sql = format!("({left} {symbol} {right})");
            (sql.len() <= 4096).then_some((sql, true))
        }
        _ => None,
    }
}

/// A successful result is schema-shaped for the pinned Ossie draft. Every
/// AikoQL section that the portable document cannot express gets a loss
/// entry; default options refuse instead of silently publishing that loss.
pub fn export(
    props: &PropertyMap,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Export, ExportFailure> {
    let empty_report = || LossReport {
        format: Format::Ossie03.as_wire().into(),
        format_version: "0.3.0.dev0".into(),
        source_digest: String::new(),
        losses: vec![],
    };
    check_stored_ontology_budget(props).map_err(|error| ExportFailure {
        error,
        report: Box::new(empty_report()),
    })?;
    let encoded = LosslessPropertyMap(props);
    let digest = bounded_source_digest(&encoded).map_err(|error| ExportFailure {
        error,
        report: Box::new(empty_report()),
    })?;
    let def = OntologyDef::from_property_map(props).map_err(|_| ExportFailure {
        error: Error {
            kind: ErrorKind::Invalid,
            code: "INTERCHANGE_ONTOLOGY_INVALID",
            message: "stored ontology is invalid",
        },
        report: Box::new(empty_report()),
    })?;
    let raw_properties = serde_json::to_value(&encoded).map_err(|_| ExportFailure {
        error: Error {
            kind: ErrorKind::Invalid,
            code: "INTERCHANGE_ONTOLOGY_INVALID",
            message: "stored ontology cannot be represented in the extension",
        },
        report: Box::new(empty_report()),
    })?;
    let mut report = LossReport {
        format: Format::Ossie03.as_wire().into(),
        format_version: "0.3.0.dev0".into(),
        source_digest: digest,
        losses: Vec::new(),
    };
    report.losses.push(entry(
        "/namespace".into(),
        "model",
        Disposition::Mapped,
        true,
        "OSSIE_MODEL_NAME",
        "ontology namespace is the Ossie model name",
    ));
    let mapped_classes: BTreeSet<_> = def.mappings.iter().map(|m| m.class.as_str()).collect();
    for name in def.classes.keys() {
        if !mapped_classes.contains(name.as_str()) {
            report.losses.push(entry(
                format!("/classes/{name}"),
                "class",
                Disposition::Dropped,
                false,
                "UNMAPPED_CLASS",
                "Ossie requires a dataset source for each exported class",
            ));
        }
    }
    let mut datasets = Vec::new();
    let mut names = BTreeSet::new();
    let mut incoming_columns: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for mapping in &def.mappings {
        for link in &mapping.links {
            incoming_columns
                .entry((&link.target_source, &link.target_type))
                .or_default()
                .insert(&link.target_column);
        }
    }
    let mut dataset_fields: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut represented_properties = BTreeSet::new();
    let mut represented_dimensions = BTreeSet::new();
    let mut represented_terms = BTreeSet::new();
    let mut represented_constraints = BTreeSet::new();
    for (index, mapping) in def.mappings.iter().enumerate() {
        let name = dataset_name(mapping);
        if !names.insert(name.clone()) {
            report.losses.push(entry(
                format!("/mappings/{index}"),
                "mapping",
                Disposition::Unsupported,
                false,
                "DUPLICATE_DATASET",
                "two mappings resolve to one Ossie dataset name",
            ));
            continue;
        }
        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
        let class = def.classes.get(&mapping.class);
        let mut physical_by_canonical: BTreeMap<String, String> = mapping.physical_columns();
        for (physical, canonical) in &mapping.property_map {
            if physical_by_canonical.get(canonical) != Some(physical) {
                report.losses.push(entry(
                    format!("/mappings/{index}/property_map/{physical}"),
                    "field",
                    Disposition::Dropped,
                    false,
                    "AMBIGUOUS_PHYSICAL_COLUMN",
                    "another physical column already supplies this canonical field",
                ));
            }
        }
        for physical in &mapping.identity {
            let canonical = mapping.property_map.get(physical).unwrap_or(physical);
            physical_by_canonical
                .entry(canonical.clone())
                .or_insert_with(|| physical.clone());
        }
        for physical in mapping.links.iter().map(|link| &link.column) {
            let canonical = mapping.property_map.get(physical).unwrap_or(physical);
            physical_by_canonical
                .entry(canonical.clone())
                .or_insert_with(|| physical.clone());
        }
        if let Some(incoming) =
            incoming_columns.get(&(mapping.source.as_str(), mapping.physical_type.as_str()))
        {
            for &physical in incoming {
                let canonical = mapping
                    .property_map
                    .get(physical)
                    .map_or(physical, String::as_str);
                physical_by_canonical
                    .entry(canonical.to_string())
                    .or_insert_with(|| physical.to_string());
            }
        }
        if let Some(class) = class {
            for canonical in &class.properties {
                physical_by_canonical
                    .entry(canonical.clone())
                    .or_insert_with(|| canonical.clone());
            }
        }
        let mut exported_columns = BTreeMap::new();
        for (canonical, physical) in physical_by_canonical {
            let Some(kind) = def
                .property_defs
                .get(&canonical)
                .and_then(|property| datatype(&property.value_type))
            else {
                report.losses.push(entry(
                    format!("/mappings/{index}/fields/{canonical}"),
                    "field",
                    Disposition::Dropped,
                    false,
                    "FIELD_DATATYPE_UNKNOWN",
                    "field has no portable declared Ossie datatype",
                ));
                continue;
            };
            let mut field = json!({
                "name": canonical,
                "expression": {"sql": sql_ident(&physical)},
                "datatype": kind,
            });
            if let Some(context) = ai_context_terms(
                &def,
                &SemanticRef::Property {
                    class: mapping.class.clone(),
                    property: canonical.clone(),
                },
                &mut report,
                &mut represented_terms,
            ) {
                field["ai_context"] = context;
            }
            let dimensions: Vec<_> = def
                .dimensions
                .iter()
                .enumerate()
                .filter(|(_, dimension)| {
                    matches!(&dimension.property, SemanticRef::Property { class, property }
                    if class == &mapping.class && property == &canonical)
                })
                .collect();
            if let [(dimension_index, _)] = dimensions.as_slice() {
                // AikoQL dimensions do not assert an Ossie time role. Date
                // datatype alone cannot establish one.
                field["dimension"] = json!({"is_time": false});
                if represented_dimensions.insert(*dimension_index) {
                    report.losses.push(entry(
                        format!("/dimensions/{dimension_index}"), "dimension", Disposition::Approximated,
                        false, "AIKOQL_EXTENSION",
                        "Ossie categorical role is inferred; dimension identity and governance remain in the AikoQL extension",
                    ));
                }
            }
            report.losses.push(entry(
                format!("/mappings/{index}/fields/{canonical}"),
                "field",
                Disposition::Mapped,
                true,
                "OSSIE_FIELD",
                "direct source column field",
            ));
            represented_properties.insert(canonical.clone());
            exported_columns.insert(canonical.clone(), physical);
            fields.insert(canonical, field);
        }
        dataset_fields.insert(name.clone(), exported_columns);
        let mut dataset = json!({
            "name": name,
            "source": mapping.physical_type,
            "fields": fields.into_values().collect::<Vec<_>>(),
            "nonportable_extensions": [{
                "vendor_name": "AIKOQL",
                "data": {"source_id": mapping.source, "class": mapping.class}
            }]
        });
        if let Some(context) = ai_context_terms(
            &def,
            &SemanticRef::Class(mapping.class.clone()),
            &mut report,
            &mut represented_terms,
        ) {
            dataset["ai_context"] = context;
        }
        if let Some(class) = class {
            if let Some(description) = &class.description {
                dataset["description"] = json!(description);
            }
            if class.parent.is_some() {
                report.losses.push(entry(
                    format!("/classes/{}/parent", mapping.class),
                    "inheritance",
                    Disposition::Dropped,
                    false,
                    "INHERITANCE_UNSUPPORTED",
                    "Ossie datasets have no class inheritance",
                ));
            }
            if !class.extra.is_empty() {
                for (key, _) in class.extra.iter() {
                    report.losses.push(entry(
                        format!("/classes/{}/extra/{key}", mapping.class),
                        "extension",
                        Disposition::Mapped,
                        false,
                        "AIKOQL_EXTENSION",
                        "unknown class property is preserved in the AikoQL vendor extension",
                    ));
                }
            }
            for (meta_key, meta_val) in [
                ("domain", class.domain.as_ref()),
                ("classification", class.classification.as_ref()),
                ("sensitivity", class.sensitivity.as_ref()),
            ] {
                if meta_val.is_some() {
                    report.losses.push(entry(
                        format!("/classes/{}/{meta_key}", mapping.class),
                        meta_key,
                        Disposition::Dropped,
                        false,
                        "AIKOQL_EXTENSION",
                        "class governance metadata is not portable to Ossie",
                    ));
                }
            }
        }
        for (field, present) in [
            ("storage", !mapping.storage.is_empty()),
            ("ttl_secs", mapping.ttl_secs.is_some()),
            ("watermark", mapping.watermark.is_some()),
            ("allow_duplicates", mapping.allow_duplicates),
            ("domain", mapping.domain.is_some()),
            ("classification", mapping.classification.is_some()),
            ("sensitivity", mapping.sensitivity.is_some()),
            ("authority", mapping.authority.is_some()),
        ] {
            if present {
                report.losses.push(entry(
                    format!("/mappings/{index}/{field}"),
                    "mapping_policy",
                    Disposition::Mapped,
                    false,
                    "AIKOQL_EXTENSION",
                    "mapping execution/policy metadata is preserved in the AikoQL vendor extension",
                ));
            }
        }
        if !mapping.asserts.is_empty() || !mapping.extra.is_empty() {
            report.losses.push(entry(
                format!("/mappings/{index}/nonportable"),
                "mapping",
                Disposition::Dropped,
                false,
                "MAPPING_SEMANTICS_UNSUPPORTED",
                "assertions, links or unknown mapping properties need an explicit adapter",
            ));
        }
        report.losses.push(entry(
            format!("/mappings/{index}"),
            "dataset",
            Disposition::Mapped,
            true,
            "OSSIE_DATASET",
            "physical mapping is an Ossie dataset",
        ));
        report.losses.push(entry(
            format!("/mappings/{index}/source"),
            "source_binding",
            Disposition::Mapped,
            false,
            "AIKOQL_SOURCE_BINDING",
            "connector id is preserved in the AikoQL vendor extension",
        ));
        if !mapping.identity.is_empty() {
            let keys: Vec<_> = mapping
                .identity
                .iter()
                .map(|physical| mapping.property_map.get(physical).unwrap_or(physical))
                .collect();
            let identity_is_exact =
                mapping
                    .identity
                    .iter()
                    .zip(&keys)
                    .all(|(physical, canonical)| {
                        dataset_fields
                            .get(&name)
                            .and_then(|fields| fields.get(canonical.as_str()))
                            == Some(physical)
                    });
            if identity_is_exact {
                dataset["primary_key"] = json!(keys);
            } else {
                report.losses.push(entry(
                    format!("/mappings/{index}/identity"),
                    "identity",
                    Disposition::Dropped,
                    false,
                    "IDENTITY_FIELD_COLLISION",
                    "identity column does not resolve to its exact physical field",
                ));
            }
        }
        let mut unique_keys = Vec::new();
        for (constraint_index, constraint) in def.constraints.iter().enumerate() {
            let ConstraintCheck::Unique { class, properties } = &constraint.check else {
                continue;
            };
            if class != &mapping.class
                || constraint.severity != ConstraintSeverity::Error
                || constraint.status != DefinitionStatus::Published
                || properties.is_empty()
            {
                continue;
            }
            let available = dataset_fields.get(&name).expect("fields inserted above");
            if properties
                .iter()
                .any(|property| !available.contains_key(property))
            {
                continue;
            }
            unique_keys.push(properties.clone());
            if represented_constraints.insert(constraint_index) {
                report.losses.push(entry(
                    format!("/constraints/{constraint_index}"), "unique_constraint",
                    Disposition::Mapped, false, "AIKOQL_EXTENSION",
                    "enforced uniqueness is an Ossie key; constraint identity and governance remain in the AikoQL extension",
                ));
            }
        }
        if !unique_keys.is_empty() {
            unique_keys.sort();
            unique_keys.dedup();
            dataset["unique_keys"] = json!(unique_keys);
        }
        datasets.push(dataset);
    }
    for (property, definition) in &def.property_defs {
        if !represented_properties.contains(property) {
            report.losses.push(entry(
                format!("/property_defs/{property}"),
                "property",
                Disposition::Dropped,
                false,
                "UNREFERENCED_PROPERTY",
                "property definition is not represented by any Ossie dataset field",
            ));
        }
        for (field, present) in [
            ("required", definition.required),
            ("nullable", definition.nullable),
            ("unit", definition.unit.is_some()),
            ("currency", definition.currency.is_some()),
            ("currency_property", definition.currency_property.is_some()),
            ("decimal", definition.decimal.is_some()),
        ] {
            if present {
                report.losses.push(entry(
                    format!("/property_defs/{property}/{field}"),
                    "property_constraint",
                    Disposition::Dropped,
                    false,
                    "PROPERTY_CONSTRAINT_UNSUPPORTED",
                    "Ossie field metadata does not enforce this AikoQL property constraint",
                ));
            }
        }
        for (key, _) in definition.extra.iter() {
            report.losses.push(entry(
                format!("/property_defs/{property}/extra/{key}"),
                "extension",
                Disposition::Mapped,
                false,
                "AIKOQL_EXTENSION",
                "unknown property metadata is preserved in the AikoQL vendor extension",
            ));
        }
    }
    let mut mapping_index: BTreeMap<(&str, &str, &str), Vec<usize>> = BTreeMap::new();
    let mut link_index: BTreeMap<(&str, &str), Vec<(usize, usize)>> = BTreeMap::new();
    for (mapping_id, mapping) in def.mappings.iter().enumerate() {
        mapping_index
            .entry((&mapping.source, &mapping.physical_type, &mapping.class))
            .or_default()
            .push(mapping_id);
        for (link_id, link) in mapping.links.iter().enumerate() {
            link_index
                .entry((&mapping.class, &link.name))
                .or_default()
                .push((mapping_id, link_id));
        }
    }
    let mut relationships = Vec::new();
    let mut used_links = BTreeSet::new();
    for (rel_index, rel) in def.relationships.values().enumerate() {
        let mut matches = Vec::new();
        if let (Some(domain), Some(range)) = (rel.domain.as_deref(), rel.range.as_deref()) {
            if let Some(candidates) = link_index.get(&(domain, rel.name.as_str())) {
                for &(source_id, link_id) in candidates {
                    let link = &def.mappings[source_id].links[link_id];
                    if let Some(targets) = mapping_index.get(&(
                        link.target_source.as_str(),
                        link.target_type.as_str(),
                        range,
                    )) {
                        if targets.len() == 1 {
                            matches.push((source_id, link_id, targets[0]));
                        }
                    }
                }
            }
        }
        let cardinality = match rel.cardinality {
            Some(Cardinality::ManyToOne) => Some("ManyToOne"),
            Some(Cardinality::OneToOne) => Some("OneToOne"),
            Some(Cardinality::OneToMany) => Some("OneToMany"),
            _ => None,
        };
        if matches.len() != 1 || cardinality.is_none() {
            report.losses.push(entry(
                format!("/relationships/{rel_index}"),
                "relationship",
                Disposition::Dropped,
                false,
                "RELATIONSHIP_WITHOUT_EXACT_JOIN",
                "relationship needs one resolvable link and an exact cardinality",
            ));
            continue;
        }
        let (source_index, link_id, target_index) = matches[0];
        let source = &def.mappings[source_index];
        let link = &source.links[link_id];
        let target = &def.mappings[target_index];
        let from_field = source
            .property_map
            .get(&link.column)
            .unwrap_or(&link.column);
        let to_field = target
            .property_map
            .get(&link.target_column)
            .unwrap_or(&link.target_column);
        let from_name = dataset_name(source);
        let to_name = dataset_name(target);
        if !names.contains(&from_name) || !names.contains(&to_name) {
            report.losses.push(entry(
                format!("/relationships/{rel_index}"),
                "relationship",
                Disposition::Dropped,
                false,
                "RELATIONSHIP_DATASET_MISSING",
                "relationship references an omitted dataset",
            ));
            continue;
        }
        if dataset_fields
            .get(&from_name)
            .and_then(|fields| fields.get(from_field))
            != Some(&link.column)
            || dataset_fields
                .get(&to_name)
                .and_then(|fields| fields.get(to_field))
                != Some(&link.target_column)
        {
            report.losses.push(entry(
                format!("/relationships/{rel_index}"),
                "relationship",
                Disposition::Dropped,
                false,
                "RELATIONSHIP_FIELD_COLLISION",
                "join field does not resolve to its exact physical column",
            ));
            continue;
        }
        used_links.insert((source_index, link_id));
        let name = format!("aikoql_{}_{}", hex(&source.class), hex(&rel.name));
        relationships.push(json!({
            "name": name,
            "from": from_name,
            "to": to_name,
            "from_columns": [from_field],
            "to_columns": [to_field],
            "cardinality": cardinality.expect("checked above"),
        }));
        report.losses.push(entry(
            format!("/relationships/{rel_index}"),
            "relationship",
            Disposition::Mapped,
            true,
            "OSSIE_RELATIONSHIP",
            "physical link and semantic relationship form an Ossie join",
        ));
        if rel.max_count.is_some() || rel.dangling_policy.is_some() || !rel.extra.is_empty() {
            report.losses.push(entry(
                format!("/relationships/{rel_index}/nonportable"),
                "relationship",
                Disposition::Mapped,
                false,
                "AIKOQL_EXTENSION",
                "relationship constraints and unknown fields are preserved in the AikoQL vendor extension",
            ));
        }
    }
    for (source_index, mapping) in def.mappings.iter().enumerate() {
        for link_index in 0..mapping.links.len() {
            if !used_links.contains(&(source_index, link_index)) {
                report.losses.push(entry(
                    format!("/mappings/{source_index}/links/{link_index}"),
                    "link",
                    Disposition::Dropped,
                    false,
                    "LINK_WITHOUT_RELATIONSHIP",
                    "physical link has no exactly mapped semantic relationship",
                ));
            }
        }
    }
    let mut metrics = Vec::new();
    for (index, metric) in def.metrics.iter().enumerate() {
        if let Some(portable) = simple_metric(metric, &def, &dataset_fields) {
            metrics.push(portable);
            report.losses.push(entry(
                format!("/metrics/{index}"),
                "metric",
                Disposition::Mapped,
                true,
                "OSSIE_METRIC",
                "typed aggregate is a portable Ossie metric",
            ));
            if metric.status != aikoql_kernel::knowledge::definitions::DefinitionStatus::Draft {
                report.losses.push(entry(
                    format!("/metrics/{index}/status"),
                    "metric_status",
                    Disposition::Mapped,
                    false,
                    "AIKOQL_EXTENSION",
                    "metric status is preserved in the AikoQL vendor extension",
                ));
            }
            if metric.name != metric.id
                || !metric.aliases.is_empty()
                || !metric.evidence_refs.is_empty()
                || metric.certification.is_some()
            {
                report.losses.push(entry(
                    format!("/metrics/{index}/nonportable"),
                    "metric_metadata",
                    Disposition::Mapped,
                    false,
                    "AIKOQL_EXTENSION",
                    "metric governance is preserved in the AikoQL vendor extension",
                ));
            }
        } else {
            report.losses.push(entry(
                format!("/metrics/{index}"),
                "metric",
                Disposition::Dropped,
                false,
                "METRIC_EXPRESSION_UNSUPPORTED",
                "metric has no exact portable Ossie expression",
            ));
        }
    }
    for (section, count) in [
        ("rules", def.rules.len()),
        ("crosswalks", def.crosswalks.len()),
    ] {
        for index in 0..count {
            report.losses.push(entry(
                format!("/{section}/{index}"),
                section,
                Disposition::Dropped,
                false,
                "SECTION_UNSUPPORTED",
                "section has no mapping in this conversion",
            ));
        }
    }
    for index in 0..def.constraints.len() {
        if !represented_constraints.contains(&index) {
            report.losses.push(entry(
                format!("/constraints/{index}"),
                "constraint",
                Disposition::Dropped,
                false,
                "SECTION_UNSUPPORTED",
                "constraint has no exact Ossie key mapping",
            ));
        }
    }
    for index in 0..def.terms.len() {
        if !represented_terms.contains(&index) {
            report.losses.push(entry(
                format!("/terms/{index}"),
                "term",
                Disposition::Dropped,
                false,
                "TERM_UNMAPPED",
                "term has no exported class or field reference",
            ));
        }
    }
    for index in 0..def.dimensions.len() {
        if !represented_dimensions.contains(&index) {
            report.losses.push(entry(
                format!("/dimensions/{index}"),
                "dimension",
                Disposition::Dropped,
                false,
                "DIMENSION_UNMAPPED",
                "dimension has no unique exported field role",
            ));
        }
    }
    for (pname, pd) in &def.property_defs {
        for (meta_key, meta_val) in [
            ("classification", pd.classification.as_ref()),
            ("sensitivity", pd.sensitivity.as_ref()),
        ] {
            if meta_val.is_some() {
                report.losses.push(entry(
                    format!("/property_defs/{pname}/{meta_key}"),
                    meta_key,
                    Disposition::Dropped,
                    false,
                    "AIKOQL_EXTENSION",
                    "property governance metadata is not portable to Ossie",
                ));
            }
        }
    }
    for (path, present) in [
        ("/version", !def.version.is_empty()),
        ("/schema_version", def.schema_version.is_some()),
        ("/origin", def.origin.is_some()),
        ("/origin_inferred", def.origin_inferred.is_some()),
    ] {
        if present {
            report.losses.push(entry(
                path.into(),
                "ontology_metadata",
                Disposition::Mapped,
                false,
                "AIKOQL_EXTENSION",
                "ontology metadata is preserved in the AikoQL vendor extension",
            ));
        }
    }
    if !def.extra.is_empty() {
        for (key, _) in def.extra.iter() {
            report.losses.push(entry(
                format!("/extra/{key}"),
                "extension",
                Disposition::Mapped,
                false,
                "AIKOQL_EXTENSION",
                "unknown ontology property is preserved in the AikoQL vendor extension",
            ));
        }
    }
    report.sort();
    if let Err(error) = bounded_json(&report) {
        return Err(ExportFailure {
            error,
            report: Box::new(empty_report()),
        });
    }
    if let Err(error) = report.check(allow_approximation, allow_drop) {
        return Err(ExportFailure {
            error,
            report: Box::new(report),
        });
    }
    if datasets.is_empty() {
        return Err(ExportFailure {
            error: Error::loss_refused(),
            report: Box::new(report),
        });
    }
    let document = json!({
        "version": "0.3.0.dev0",
        "name": def.namespace,
        "datasets": datasets,
        "relationships": relationships,
        "metrics": metrics,
        "nonportable_extensions": [{
            "vendor_name": "AIKOQL",
            "data": {"ontology_version": def.version, "aikoql_properties": raw_properties}
        }]
    });
    if let Err(error) = bounded_json(&document) {
        return Err(ExportFailure {
            error,
            report: Box::new(report),
        });
    }
    Ok(Export { document, report })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::knowledge::definitions::DefinitionStatus;
    use aikoql_kernel::knowledge::kom::Value as KValue;
    use aikoql_kernel::knowledge::ontology::{Cardinality, ClassDef, LinkDef, PropertyDef, RelDef};

    fn mapped() -> OntologyDef {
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
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "orders".into(),
            class: "Order".into(),
            identity: vec!["id".into()],
            ..MappingEntry::default()
        });
        def
    }

    #[test]
    fn ossie_export_simple_mapping_is_pinned_schema_shaped() {
        let out = export(&mapped().to_property_map(), false, false).unwrap();
        let schema: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/ossie-0.3.0.dev0-schema.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<_> = validator
            .iter_errors(&out.document)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "pinned Ossie schema: {errors:?}");
        assert_eq!(out.document["version"], "0.3.0.dev0");
        assert_eq!(out.document["name"], "shop");
        assert_eq!(out.document["datasets"].as_array().unwrap().len(), 1);
        let dataset = &out.document["datasets"][0];
        assert_eq!(dataset["source"], "orders");
        assert_eq!(dataset["primary_key"], json!(["id"]));
        assert_eq!(dataset["fields"][0]["expression"]["sql"], "\"id\"");
        assert_eq!(dataset["fields"][0]["datatype"], "Integer");
        assert_eq!(
            dataset["nonportable_extensions"][0]["data"]["source_id"],
            "pg"
        );
        assert!(out
            .report
            .losses
            .iter()
            .all(|l| l.disposition == Disposition::Mapped));
    }

    #[test]
    fn ossie_yaml_and_json_export_share_the_typed_model() {
        let props = mapped().to_property_map();
        let json = export(&props, false, false).unwrap();
        let yaml = export_yaml(&props, false, false).unwrap();
        let text = yaml.document.as_str().unwrap();
        let parsed = super::super::preflight_import(Format::Ossie03, text).unwrap();
        assert_eq!(parsed.document(), &json.document);
        assert_eq!(yaml.report, json.report);
    }

    #[test]
    fn ossie_exports_property_dimension_marker_and_metadata_loss() {
        use aikoql_kernel::knowledge::definitions::{DimensionDef, SemanticRef};
        let mut def = mapped();
        def.dimensions.push(DimensionDef {
            id: "order_id".into(),
            name: "Order ID".into(),
            aliases: Vec::new(),
            description: None,
            property: SemanticRef::Property {
                class: "Order".into(),
                property: "id".into(),
            },
            levels: Vec::new(),
            unit: None,
            evidence_refs: Vec::new(),
            status: DefinitionStatus::Draft,
        });
        let out = export(&def.to_property_map(), true, false).unwrap();
        assert_eq!(
            out.document["datasets"][0]["fields"][0]["dimension"]["is_time"],
            false
        );
        assert!(out
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/dimensions/0"
                && entry.disposition == Disposition::Approximated
                && !entry.portable));

        // A date-valued category is still categorical. The ontology does not
        // assert an Ossie time role merely by declaring a Date datatype.
        def.property_defs.get_mut("id").unwrap().value_type = "Date".into();
        let out = export(&def.to_property_map(), true, false).unwrap();
        assert_eq!(
            out.document["datasets"][0]["fields"][0]["dimension"]["is_time"],
            false
        );
    }

    #[test]
    fn ossie_exports_term_synonyms_as_reported_ai_context() {
        use aikoql_kernel::knowledge::definitions::{SemanticRef, TermAlias, TermDef};
        let mut def = mapped();
        def.terms.push(TermDef {
            id: "purchase".into(),
            label: "Purchase".into(),
            aliases: vec![TermAlias {
                text: "buy".into(),
                ..TermAlias::default()
            }],
            description: None,
            refers_to: SemanticRef::Class("Order".into()),
            locale: None,
            domain: None,
            evidence_refs: Vec::new(),
            status: DefinitionStatus::Approved,
        });
        let out = export(&def.to_property_map(), true, false).unwrap();
        assert_eq!(
            out.document["datasets"][0]["ai_context"]["synonyms"],
            json!(["Purchase", "buy"])
        );
        assert!(out.report.losses.iter().any(
            |entry| entry.path == "/terms/0" && entry.disposition == Disposition::Approximated
        ));
    }

    #[test]
    fn ossie_exports_enforced_unique_constraint_as_unique_key() {
        use aikoql_kernel::knowledge::definitions::{
            ConstraintCheck, ConstraintDef, ConstraintSeverity,
        };
        let mut def = mapped();
        def.classes
            .get_mut("Order")
            .unwrap()
            .properties
            .push("code".into());
        def.property_defs.insert(
            "code".into(),
            PropertyDef {
                name: "code".into(),
                value_type: "Text".into(),
                ..PropertyDef::default()
            },
        );
        def.constraints.push(ConstraintDef {
            id: "unique_code".into(),
            check: ConstraintCheck::Unique {
                class: "Order".into(),
                properties: vec!["code".into()],
            },
            severity: ConstraintSeverity::Error,
            status: DefinitionStatus::Published,
        });
        let out = export(&def.to_property_map(), false, false).unwrap();
        assert_eq!(
            out.document["datasets"][0]["unique_keys"],
            json!([["code"]])
        );
        assert!(out
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/constraints/0"
                && entry.disposition == Disposition::Mapped
                && !entry.portable));
    }

    #[test]
    fn ossie_export_unmapped_class_reports_loss_even_with_opt_in() {
        let mut def = mapped();
        def.classes.insert(
            "Unmapped".into(),
            ClassDef {
                name: "Unmapped".into(),
                ..ClassDef::default()
            },
        );
        let failed = export(&def.to_property_map(), false, false).err().unwrap();
        assert_eq!(failed.error.kind, ErrorKind::LossRefused);
        assert_eq!(failed.report.losses[0].reason_code, "UNMAPPED_CLASS");
        let out = export(&def.to_property_map(), false, true).unwrap();
        assert!(out
            .report
            .losses
            .iter()
            .any(|e| e.reason_code == "UNMAPPED_CLASS"));
    }

    #[test]
    fn ossie_export_inventories_nonportable_governance_and_origin() {
        use aikoql_kernel::knowledge::definitions::{Aggregation, MetricDef, OnEmpty};
        use aikoql_kernel::knowledge::metric::{AggFunc, MetricExpr};
        use aikoql_kernel::knowledge::ontology::OntologyOrigin;
        let mut def = mapped();
        def.schema_version = Some(2);
        def.origin = Some(OntologyOrigin::Manual);
        def.origin_inferred = Some(false);
        def.metrics.push(MetricDef {
            id: "orders".into(),
            name: "orders".into(),
            expression: MetricExpr::Agg {
                func: AggFunc::Count,
                arg: Box::new(MetricExpr::Property {
                    class: "Order".into(),
                    property: "id".into(),
                }),
                filter: None,
            },
            aliases: Vec::new(),
            description: None,
            grain: vec![aikoql_kernel::knowledge::definitions::SemanticRef::Class(
                "Order".into(),
            )],
            dimensions: Vec::new(),
            filters: Vec::new(),
            unit: None,
            aggregation: Some(Aggregation::Additive),
            time: None,
            on_empty: Some(OnEmpty::Zero),
            evidence_refs: Vec::new(),
            certification: None,
            status: DefinitionStatus::Approved,
        });
        let out = export(&def.to_property_map(), false, false).unwrap();
        for path in [
            "/schema_version",
            "/origin",
            "/origin_inferred",
            "/metrics/0/status",
        ] {
            assert!(
                out.report.losses.iter().any(|entry| entry.path == path
                    && entry.reason_code == "AIKOQL_EXTENSION"
                    && !entry.portable),
                "missing {path}: {:?}",
                out.report.losses
            );
        }
    }

    #[test]
    fn ossie_exports_closed_count_distinct_and_arithmetic_metrics() {
        use aikoql_kernel::knowledge::definitions::{Aggregation, MetricDef, OnEmpty};
        use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal, MetricExpr};
        let mut def = mapped();
        let property = MetricExpr::Property {
            class: "Order".into(),
            property: "id".into(),
        };
        for (id, func, arg, aggregation, on_empty) in [
            (
                "distinct_id",
                AggFunc::CountDistinct,
                property.clone(),
                Aggregation::NonAdditive,
                OnEmpty::Zero,
            ),
            (
                "double_id",
                AggFunc::Sum,
                MetricExpr::Arith {
                    op: ArithOp::Mul,
                    left: Box::new(property),
                    right: Box::new(MetricExpr::Literal {
                        value: Literal::Int(2),
                        unit: None,
                        currency: None,
                    }),
                },
                Aggregation::Additive,
                OnEmpty::Null,
            ),
        ] {
            def.metrics.push(MetricDef {
                id: id.into(),
                name: id.into(),
                aliases: Vec::new(),
                description: None,
                expression: MetricExpr::Agg {
                    func,
                    arg: Box::new(arg),
                    filter: None,
                },
                grain: vec![SemanticRef::Class("Order".into())],
                dimensions: Vec::new(),
                filters: Vec::new(),
                unit: None,
                aggregation: Some(aggregation),
                time: None,
                on_empty: Some(on_empty),
                evidence_refs: Vec::new(),
                certification: None,
                status: DefinitionStatus::Draft,
            });
        }
        let out = export(&def.to_property_map(), false, false).unwrap();
        let sql: Vec<_> = out.document["metrics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|metric| metric["expression"]["sql"].as_str().unwrap())
            .collect();
        let dataset = out.document["datasets"][0]["name"].as_str().unwrap();
        assert_eq!(
            sql,
            [
                format!("COUNT(DISTINCT \"{dataset}\".\"id\")"),
                format!("SUM((\"{dataset}\".\"id\" * 2))")
            ]
        );
    }

    #[test]
    fn ossie_unknown_ontology_keys_survive_in_nonportable_extension() {
        let mut props = mapped().to_property_map();
        props.insert("future_section".into(), KValue::Text("kept".into()));
        let out = export(&props, false, false).unwrap();
        assert_eq!(
            out.document["nonportable_extensions"][0]["data"]["aikoql_properties"]
                ["future_section"]["Text"],
            "kept"
        );
        assert!(out.report.losses.iter().any(|l| {
            l.path == "/extra/future_section" && l.disposition == Disposition::Mapped && !l.portable
        }));
    }

    #[test]
    fn ossie_unknown_float_bits_survive_in_nonportable_extension() {
        let mut props = mapped().to_property_map();
        let bits = 0x7ff8_0000_0000_0042_u64;
        props.insert("future_float".into(), KValue::Float(f64::from_bits(bits)));
        let out = export(&props, false, false).unwrap();
        assert_eq!(
            out.document["nonportable_extensions"][0]["data"]["aikoql_properties"]["future_float"]
                ["FloatBits"],
            format!("{bits:016x}")
        );
    }

    #[test]
    fn ossie_linked_relationship_has_real_join_fields() {
        let mut def = mapped();
        def.property_defs.insert(
            "customer_id".into(),
            PropertyDef {
                name: "customer_id".into(),
                value_type: "Int".into(),
                ..PropertyDef::default()
            },
        );
        def.classes.insert(
            "Customer".into(),
            ClassDef {
                name: "Customer".into(),
                properties: vec!["id".into()],
                ..ClassDef::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "customers".into(),
            class: "Customer".into(),
            identity: vec!["id".into()],
            ..MappingEntry::default()
        });
        def.mappings[0].links.push(LinkDef {
            name: "customer".into(),
            column: "customer_id".into(),
            target_source: "pg".into(),
            target_type: "customers".into(),
            target_column: "id".into(),
            ..LinkDef::default()
        });
        def.relationships.insert(
            ("customer".into(), Some("Order".into())),
            RelDef {
                name: "customer".into(),
                domain: Some("Order".into()),
                range: Some("Customer".into()),
                cardinality: Some(Cardinality::ManyToOne),
                ..RelDef::default()
            },
        );
        let out = export(&def.to_property_map(), false, true).unwrap();
        assert_eq!(
            out.document["relationships"].as_array().unwrap().len(),
            1,
            "{:?}",
            out.report.losses
        );
        let rel = &out.document["relationships"][0];
        assert_eq!(rel["from_columns"], json!(["customer_id"]));
        assert_eq!(rel["to_columns"], json!(["id"]));
        assert_eq!(rel["cardinality"], "ManyToOne");
        let schema: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/ossie-0.3.0.dev0-schema.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<_> = validator
            .iter_errors(&out.document)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "pinned Ossie schema: {errors:?}");
    }

    #[test]
    fn ossie_untyped_join_column_cannot_claim_portable_relationship() {
        let mut def = mapped();
        def.classes.insert(
            "Customer".into(),
            ClassDef {
                name: "Customer".into(),
                ..ClassDef::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "customers".into(),
            class: "Customer".into(),
            ..MappingEntry::default()
        });
        def.mappings[0].links.push(LinkDef {
            name: "customer".into(),
            column: "customer_id".into(),
            target_source: "pg".into(),
            target_type: "customers".into(),
            target_column: "external_id".into(),
            ..LinkDef::default()
        });
        def.relationships.insert(
            ("customer".into(), Some("Order".into())),
            RelDef {
                name: "customer".into(),
                domain: Some("Order".into()),
                range: Some("Customer".into()),
                cardinality: Some(Cardinality::ManyToOne),
                ..RelDef::default()
            },
        );
        let out = export(&def.to_property_map(), false, true).unwrap();
        assert!(out.document["relationships"].as_array().unwrap().is_empty());
        let target = out.document["datasets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dataset| dataset["nonportable_extensions"][0]["data"]["class"] == "Customer")
            .unwrap();
        assert!(!target["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field["name"] == "external_id"));
        assert!(out.report.losses.iter().any(|entry| {
            entry.path == "/relationships/0" && entry.disposition == Disposition::Dropped
        }));
    }

    #[test]
    fn ossie_join_field_collision_is_reported_instead_of_misjoined() {
        let mut def = mapped();
        def.classes.insert(
            "Customer".into(),
            ClassDef {
                name: "Customer".into(),
                ..ClassDef::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "customers".into(),
            class: "Customer".into(),
            property_map: BTreeMap::from([("different_id".into(), "external_id".into())]),
            ..MappingEntry::default()
        });
        def.mappings[0].links.push(LinkDef {
            name: "customer".into(),
            column: "customer_id".into(),
            target_source: "pg".into(),
            target_type: "customers".into(),
            target_column: "external_id".into(),
            ..LinkDef::default()
        });
        def.relationships.insert(
            ("customer".into(), Some("Order".into())),
            RelDef {
                name: "customer".into(),
                domain: Some("Order".into()),
                range: Some("Customer".into()),
                cardinality: Some(Cardinality::ManyToOne),
                ..RelDef::default()
            },
        );
        let failed = export(&def.to_property_map(), false, false).err().unwrap();
        assert!(failed.report.losses.iter().any(|entry| {
            entry.reason_code == "RELATIONSHIP_FIELD_COLLISION"
                && entry.disposition == Disposition::Dropped
        }));
        let allowed = export(&def.to_property_map(), false, true).unwrap();
        assert!(allowed.document["relationships"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn ossie_export_refuses_ambiguous_physical_columns_without_silent_loss() {
        let mut def = mapped();
        def.mappings[0].property_map = BTreeMap::from([
            ("current_id".into(), "id".into()),
            ("legacy_id".into(), "id".into()),
        ]);
        let result = export(&def.to_property_map(), false, false);
        assert!(
            result.is_err(),
            "two distinct physical fields map to one canonical field; lossless export must refuse"
        );
        let failure = result.err().unwrap();
        assert!(
            failure.report.losses.iter().any(|entry| {
                entry.path.contains("legacy_id") || entry.path.contains("current_id")
            }),
            "the complete loss inventory must name the colliding physical field"
        );
    }

    #[test]
    fn ossie_export_inventory_includes_unreferenced_property_definition() {
        let mut def = mapped();
        def.property_defs.insert(
            "orphan".into(),
            PropertyDef {
                name: "orphan".into(),
                value_type: "Text".into(),
                ..PropertyDef::default()
            },
        );
        let outcome = export(&def.to_property_map(), false, false);
        match outcome {
            Ok(output) => assert!(
                output.report.losses.iter().any(|entry| entry.path.contains("orphan")),
                "the report must inventory a property definition missing from the portable document"
            ),
            Err(failure) => assert!(
                failure
                    .report
                    .losses
                    .iter()
                    .any(|entry| entry.path.contains("orphan")),
                "a refused export must still inventory the unreferenced property definition"
            ),
        }
    }

    #[test]
    fn ossie_export_reports_property_constraints_it_cannot_portably_express() {
        let mut def = mapped();
        let property = def.property_defs.get_mut("id").unwrap();
        property.required = true;
        property.unit = Some("kg".into());
        let failure = export(&def.to_property_map(), false, false).expect_err(
            "an Ossie field datatype alone does not preserve AikoQL required and unit semantics",
        );
        assert_eq!(failure.error.kind, ErrorKind::LossRefused);
        for field in ["required", "unit"] {
            assert!(failure.report.losses.iter().any(|entry| {
                entry.path == format!("/property_defs/id/{field}")
                    && entry.disposition == Disposition::Dropped
            }));
        }
    }

    #[test]
    fn ossie_import_of_exported_subset_requires_binding_and_round_trips() {
        let out = export(&mapped().to_property_map(), false, false).unwrap();
        let source = out.document.to_string();
        let parsed = super::super::preflight_import(Format::Ossie03, &source).unwrap();
        let dataset = out.document["datasets"][0]["name"].as_str().unwrap();
        let refused = import(&parsed, &BTreeMap::new(), false, false)
            .err()
            .unwrap();
        assert_eq!(refused.error.kind, ErrorKind::LossRefused);
        let bindings = BTreeMap::from([(dataset.to_string(), "pg".to_string())]);
        let imported = import(&parsed, &bindings, false, false).unwrap();
        assert_eq!(imported.definition.namespace, "shop");
        assert_eq!(imported.definition.classes.len(), 1);
        assert_eq!(imported.definition.mappings[0].source, "pg");
        assert_eq!(imported.definition.mappings[0].physical_type, "orders");
        assert_eq!(imported.definition.mappings[0].identity, vec!["id"]);
        let again = export(&imported.definition.to_property_map(), false, false).unwrap();
        assert_eq!(again.document["datasets"], out.document["datasets"]);
    }

    #[test]
    fn ossie_extension_cannot_override_explicit_source_binding_even_with_drop_opt_in() {
        let out = export(&mapped().to_property_map(), false, false).unwrap();
        let parsed =
            super::super::preflight_import(Format::Ossie03, &out.document.to_string()).unwrap();
        let dataset = out.document["datasets"][0]["name"].as_str().unwrap();
        assert!(import(&parsed, &BTreeMap::new(), true, true).is_err());
        let wrong = BTreeMap::from([(dataset.to_owned(), "another_tenant_source".to_owned())]);
        assert!(import(&parsed, &wrong, true, true).is_err());
    }

    #[test]
    fn ossie_vendor_extensions_are_inventoried_on_exact_round_trip() {
        let out = export(&mapped().to_property_map(), false, false).unwrap();
        let mut document = out.document;
        document["nonportable_extensions"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "vendor_name": "OTHER", "data": {"canary": "secret"}
            }));
        document["datasets"][0]["nonportable_extensions"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "vendor_name": "OTHER", "data": {"nested": true}
            }));
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let dataset = document["datasets"][0]["name"].as_str().unwrap();
        let bindings = BTreeMap::from([(dataset.to_owned(), "pg".to_owned())]);
        let refused = import(&parsed, &bindings, false, false).unwrap_err();
        for path in [
            "/nonportable_extensions/1",
            "/datasets/0/nonportable_extensions/1",
        ] {
            assert!(
                refused.report.losses.iter().any(|entry| entry.path == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn ossie_extension_inventory_counts_many_duplicate_occurrences() {
        let out = export(&mapped().to_property_map(), false, false).unwrap();
        let mut document = out.document;
        let extensions = document["nonportable_extensions"].as_array_mut().unwrap();
        for _ in 0..1_000 {
            extensions.push(json!({"vendor_name": "OTHER", "data": {"canary": true}}));
        }
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let dataset = document["datasets"][0]["name"].as_str().unwrap();
        let bindings = BTreeMap::from([(dataset.to_owned(), "pg".to_owned())]);
        let imported = import(&parsed, &bindings, true, true).unwrap();
        let occurrences = imported
            .report
            .losses
            .iter()
            .filter(|entry| {
                entry.reason_code == "VENDOR_EXTENSION_UNSUPPORTED"
                    && entry.path.starts_with("/nonportable_extensions/")
            })
            .count();
        assert_eq!(occurrences, 1_000);
    }

    #[test]
    fn ossie_unsupported_source_still_reports_nested_constructs() {
        let document = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [{
                "name": "orders", "source": {"kind": "table", "identifier": ["public", "orders"]},
                "description": "Orders", "primary_key": ["id"],
                "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]
            }]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let failure = import(&parsed, &bindings, false, false).unwrap_err();
        for path in [
            "/datasets/0/source",
            "/datasets/0/description",
            "/datasets/0/primary_key",
            "/datasets/0/fields/0",
        ] {
            assert!(
                failure.report.losses.iter().any(|entry| entry.path == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn ossie_unsupported_field_expression_reports_nested_metadata() {
        let document = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": "orders", "source": "orders", "fields": [{
                "name": "amount", "expression": {"sql": "amount + 1"},
                "datatype": "Integer", "dimension": {"is_time": false},
                "ai_context": "reporting", "extended_metadata": {},
                "nonportable_extensions": [{"vendor_name": "OTHER", "data": {"x": 1}}]
            }]}]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let failure = import(&parsed, &bindings, false, false).unwrap_err();
        for path in [
            "/datasets/0/fields/0",
            "/datasets/0/fields/0/datatype",
            "/datasets/0/fields/0/dimension",
            "/datasets/0/fields/0/ai_context",
            "/datasets/0/fields/0/extended_metadata",
            "/datasets/0/fields/0/nonportable_extensions",
        ] {
            assert!(
                failure.report.losses.iter().any(|entry| entry.path == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn ossie_portable_import_reports_each_unmapped_metadata_construct() {
        let document = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": "orders", "source": "orders",
                "unique_keys": [["amount"]], "ai_context": "orders context",
                "fields": [{"name": "amount", "expression": {"sql": "\"amount\""},
                    "datatype": "Integer", "dimension": {"is_time": false},
                    "description": "amount context",
                    "nonportable_extensions": [{"vendor_name": "OTHER", "data": {"x": 1}}]}]}],
            "metrics": [{"name": "revenue", "expression": {"sql": "SUM(\"orders\".\"amount\")"},
                "display_name": "Revenue", "ai_context": "metric context"}]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let failed = import(&parsed, &bindings, false, false).unwrap_err();
        for path in [
            "/datasets/0/unique_keys",
            "/datasets/0/unique_keys/0",
            "/datasets/0/ai_context",
            "/datasets/0/fields/0/dimension",
            "/datasets/0/fields/0/description",
            "/datasets/0/fields/0/nonportable_extensions/0",
            "/metrics/0/display_name",
            "/metrics/0/ai_context",
        ] {
            assert!(
                failed.report.losses.iter().any(|entry| entry.path == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn ossie_missing_datatype_is_a_complete_loss_refusal() {
        let document = json!({"version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": "orders", "source": "orders", "fields": [
                {"name": "id", "expression": {"sql": "\"id\""}}]}]});
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let failed = import(&parsed, &bindings, false, false).unwrap_err();
        assert_eq!(failed.error.kind, ErrorKind::LossRefused);
        assert!(failed
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/datasets/0/fields/0"
                && entry.reason_code == "FIELD_DATATYPE_UNKNOWN"));
        assert!(!failed
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/datasets/0/fields/0"
                && entry.disposition == Disposition::Mapped));
    }

    #[test]
    fn ossie_partial_composite_key_is_never_adopted_as_shorter_identity() {
        let document = json!({"version": "0.3.0.dev0", "name": "shop",
        "datasets": [{"name": "orders", "source": "orders", "primary_key": ["a", "b"],
            "fields": [
                {"name": "a", "expression": {"sql": "\"a\""}, "datatype": "Integer"},
                {"name": "b", "expression": {"sql": "a + 1"}, "datatype": "Integer"}
            ]}]});
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let accepted = import(&parsed, &bindings, false, true).unwrap();
        assert!(accepted.definition.mappings[0].identity.is_empty());
        assert!(accepted
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/datasets/0/primary_key"
                && entry.disposition == Disposition::Dropped));
    }

    #[test]
    fn ossie_external_document_imports_direct_fields_without_vendor_extension() {
        let document = json!({
            "version": "0.3.0.dev0",
            "name": "shop",
            "datasets": [{
                "name": "orders",
                "source": "orders",
                "primary_key": ["id"],
                "fields": [{
                    "name": "id",
                    "expression": {"sql": "\"id\""},
                    "datatype": "Integer"
                }]
            }]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let imported = import(&parsed, &bindings, false, false).unwrap();
        assert_eq!(imported.definition.namespace, "shop");
        assert!(imported.definition.classes.contains_key("orders"));
        assert_eq!(imported.definition.mappings[0].identity, vec!["id"]);
        assert_eq!(imported.definition.property_defs["id"].value_type, "Int");
        assert!(imported
            .report
            .losses
            .iter()
            .all(|loss| { loss.disposition == Disposition::Mapped }));
    }

    #[test]
    fn ossie_external_single_column_relationship_becomes_link_and_semantic_relation() {
        let document = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [
                {"name": "orders", "source": "orders", "fields": [
                    {"name": "customer_id", "expression": {"sql": "\"customer_id\""}, "datatype": "Integer"}]},
                {"name": "customers", "source": "customers", "fields": [
                    {"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}
            ],
            "relationships": [{"name": "customer", "from": "orders", "to": "customers",
                "from_columns": ["customer_id"], "to_columns": ["id"], "cardinality": "ManyToOne"}]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([
            ("orders".into(), "pg".into()),
            ("customers".into(), "pg".into()),
        ]);
        let imported = import(&parsed, &bindings, false, false).unwrap();
        assert_eq!(imported.definition.relationships.len(), 1);
        let orders = imported
            .definition
            .mappings
            .iter()
            .find(|m| m.class == "orders")
            .unwrap();
        assert_eq!(orders.links.len(), 1);
        assert_eq!(orders.links[0].column, "customer_id");
        assert_eq!(orders.links[0].target_column, "id");
    }

    #[test]
    fn ossie_external_portable_sum_becomes_typed_metric() {
        let document = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": "orders", "source": "orders", "fields": [
                {"name": "amount", "expression": {"sql": "\"amount\""}, "datatype": "Integer"}]}],
            "metrics": [{"name": "revenue", "expression": {"sql": "SUM(\"orders\".\"amount\")"}}]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let imported = import(&parsed, &bindings, false, false).unwrap();
        assert_eq!(imported.definition.metrics.len(), 1);
        assert_eq!(imported.definition.metrics[0].id, "revenue");
        let exported = export(&imported.definition.to_property_map(), false, false).unwrap();
        let expected = format!(
            "SUM({}.\"amount\")",
            sql_ident(&dataset_name(&imported.definition.mappings[0]))
        );
        assert_eq!(
            exported.document["metrics"][0]["expression"]["sql"],
            expected
        );
    }

    #[test]
    fn ossie_extension_cannot_claim_certified_metric_from_import() {
        let external = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": "orders", "source": "orders", "fields": [
                {"name": "amount", "expression": {"sql": "\"amount\""}, "datatype": "Integer"}]}],
            "metrics": [{"name": "revenue", "expression": {"sql": "SUM(\"orders\".\"amount\")"}}]
        });
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let parsed =
            super::super::preflight_import(Format::Ossie03, &external.to_string()).unwrap();
        let definition = import(&parsed, &bindings, false, false).unwrap().definition;
        let mut document = export(&definition.to_property_map(), false, false)
            .unwrap()
            .document;
        let metric = &mut document["nonportable_extensions"][0]["data"]["aikoql_properties"]
            ["metrics"]["List"][0]["Map"];
        metric["status"] = json!({"Text": "certified"});
        metric["certification"] = json!({"Text": "attacker-claim"});
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let dataset = document["datasets"][0]["name"].as_str().unwrap();
        let bindings = BTreeMap::from([(dataset.to_owned(), "pg".into())]);
        let converted = import(&parsed, &bindings, false, false);
        assert!(
            converted.is_err()
                || converted.as_ref().is_ok_and(|output| {
                    output.definition.metrics.iter().all(|metric| {
                        metric.certification.is_none() && metric.status == DefinitionStatus::Draft
                    })
                })
        );
        let accepted = import(&parsed, &bindings, false, true).unwrap();
        assert_eq!(
            accepted.definition.metrics[0].status,
            DefinitionStatus::Draft
        );
        assert_eq!(accepted.definition.metrics[0].certification, None);
        assert!(accepted
            .report
            .losses
            .iter()
            .any(|entry| entry.reason_code == "IMPORTED_GOVERNANCE_UNTRUSTED"));
    }

    #[test]
    fn ossie_conflicting_shared_property_types_are_rejected_even_with_drop_opt_in() {
        let document = json!({
            "version": "0.3.0.dev0", "name": "shop",
            "datasets": [
                {"name": "orders", "source": "orders", "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]},
                {"name": "customers", "source": "customers", "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "String"}]}
            ]
        });
        let parsed =
            super::super::preflight_import(Format::Ossie03, &document.to_string()).unwrap();
        let bindings = BTreeMap::from([
            ("orders".into(), "pg".into()),
            ("customers".into(), "pg".into()),
        ]);
        let failed = import(&parsed, &bindings, true, true).unwrap_err();
        assert_eq!(failed.error.code, "INTERCHANGE_PROPERTY_TYPE_CONFLICT");
    }

    #[test]
    fn ossie_export_enforces_construct_budget_on_stored_ontology() {
        let mut props = mapped().to_property_map();
        for index in 0..=super::super::MAX_CONSTRUCTS {
            props.insert(format!("extension_{index:05}"), KValue::Bool(true));
        }
        let failure = export(&props, false, false)
            .expect_err("an ontology with more than 10,000 extension constructs must be refused");
        assert_eq!(failure.error.kind, ErrorKind::TooLarge);
    }

    #[test]
    fn ossie_export_bounds_loss_report_bytes() {
        let mut props = mapped().to_property_map();
        for index in 0..9_000 {
            props.insert(
                format!("extension_{index:05}_{}", "x".repeat(350)),
                KValue::Bool(true),
            );
        }
        let outcome = export(&props, false, false);
        match outcome {
            Ok(output) => assert!(
                bounded_json(&output.report).is_ok(),
                "successful conversion returned a report above the 4 MiB output budget"
            ),
            Err(failure) => {
                assert_eq!(failure.error.kind, ErrorKind::TooLarge);
            }
        }
    }

    #[test]
    fn p12_ossie_supports_datetime_json_and_reports_policy_metadata_loss() {
        let mut def = mapped();
        def.property_defs.insert(
            "created_at".into(),
            PropertyDef {
                name: "created_at".into(),
                value_type: "DateTime".into(),
                ..Default::default()
            },
        );
        def.property_defs.insert(
            "payload".into(),
            PropertyDef {
                name: "payload".into(),
                value_type: "Json".into(),
                ..Default::default()
            },
        );
        def.classes
            .get_mut("Order")
            .unwrap()
            .properties
            .extend(["created_at".into(), "payload".into()]);
        def.mappings[0]
            .property_map
            .insert("created_at".into(), "created_at".into());
        def.mappings[0]
            .property_map
            .insert("payload".into(), "payload".into());
        def.mappings[0].storage = "cached".into();
        def.mappings[0].ttl_secs = Some(300);
        def.mappings[0].domain = Some("commerce".into());
        def.mappings[0].classification = Some("internal".into());

        let props = def.to_property_map();
        let exported = export(&props, true, true).unwrap();
        let fields = exported.document["datasets"][0]["fields"]
            .as_array()
            .unwrap();
        assert!(fields
            .iter()
            .any(|f| f["name"] == "created_at" && f["datatype"] == "Timestamp"));
        assert!(fields
            .iter()
            .any(|f| f["name"] == "payload" && f["datatype"] == "Json"));
        let loss_paths: Vec<&str> = exported
            .report
            .losses
            .iter()
            .filter(|l| l.reason_code == "AIKOQL_EXTENSION")
            .map(|l| l.path.as_str())
            .collect();
        for want in [
            "/mappings/0/storage",
            "/mappings/0/ttl_secs",
            "/mappings/0/domain",
            "/mappings/0/classification",
        ] {
            assert!(
                loss_paths.contains(&want),
                "missing AIKOQL_EXTENSION loss for {want}: {loss_paths:?}"
            );
        }
    }

    #[test]
    fn red_team_ossie_reports_class_and_property_governance_metadata() {
        let mut def = mapped();
        let c = def.classes.get_mut("Order").unwrap();
        c.domain = Some("commerce".into());
        c.classification = Some("confidential".into());
        c.sensitivity = Some("high".into());
        let p = def.property_defs.values_mut().next().unwrap();
        p.classification = Some("restricted".into());
        p.sensitivity = Some("pii".into());
        let props = def.to_property_map();
        let err = export(&props, false, false).unwrap_err();
        assert_eq!(err.error.code, "INTERCHANGE_LOSS_REFUSED");
        let exp = export(&props, true, true).unwrap();
        let paths: Vec<&str> = exp.report.losses.iter().map(|l| l.path.as_str()).collect();
        assert!(paths.iter().any(|p| p == &"/classes/Order/domain"));
        assert!(paths.iter().any(|p| p == &"/classes/Order/classification"));
        assert!(paths.iter().any(|p| p == &"/classes/Order/sensitivity"));
        assert!(paths.iter().any(|p| p.ends_with("/classification")));
        assert!(paths.iter().any(|p| p.ends_with("/sensitivity")));
    }
}
