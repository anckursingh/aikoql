//! Closed, proposal-only projection of dbt Core 1.12 model-embedded semantic YAML.

use super::{
    bounded_json, BoundedReport, Disposition, Error, ErrorKind, Format, LossEntry, LossReport,
    LosslessPropertyMap, Preflight, MAX_OUTPUT_BYTES,
};
use aikoql_kernel::knowledge::definitions::{
    Aggregation, DefinitionStatus, DimensionDef, MetricDef, OnEmpty, SemanticRef,
};
use aikoql_kernel::knowledge::metric::{AggFunc, MetricExpr};
use aikoql_kernel::knowledge::ontology::{
    Cardinality, ClassDef, LinkDef, MappingEntry, OntologyDef, PropertyDef, RelDef,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
pub struct Import {
    pub definition: OntologyDef,
    pub report: LossReport,
}

#[derive(Debug)]
pub struct ImportFailure {
    pub error: Error,
    pub report: Box<LossReport>,
}

fn failure(error: Error, report: impl Into<LossReport>) -> ImportFailure {
    ImportFailure {
        error,
        report: Box::new(report.into()),
    }
}

fn error(kind: ErrorKind, code: &'static str, message: &'static str) -> Error {
    Error {
        kind,
        code,
        message,
    }
}

fn budget_dimension_refs<'a>(
    used: &mut usize,
    dimensions: impl Iterator<Item = &'a str>,
    report: &LossReport,
) -> Result<(), ImportFailure> {
    for id in dimensions {
        // direct_name admits only ASCII letters, digits and underscore, so
        // the tagged JSON form {"Text":"..."} has no escaping expansion.
        let bytes = id.len().saturating_add(11);
        *used = used.saturating_add(bytes);
        if *used > MAX_OUTPUT_BYTES {
            return Err(failure(
                error(
                    ErrorKind::TooLarge,
                    "INTERCHANGE_OUTPUT_TOO_LARGE",
                    "conversion output exceeds byte limit",
                ),
                report.clone(),
            ));
        }
    }
    Ok(())
}

fn entry(path: String, construct: &str, disposition: Disposition, code: &str) -> LossEntry {
    LossEntry {
        path,
        construct: construct.into(),
        disposition,
        portable: disposition == Disposition::Mapped,
        reason_code: code.into(),
        explanation: match disposition {
            Disposition::Mapped => "the declared construct has an exact typed mapping",
            Disposition::Approximated => "the target changes this construct's semantics",
            Disposition::Dropped => "this construct has no supported typed mapping",
            Disposition::Unsupported => "this construct cannot be converted",
        }
        .into(),
    }
}

fn mapped(report: &mut BoundedReport, path: String, construct: &str) {
    report.push(entry(
        path,
        construct,
        Disposition::Mapped,
        "DBT_IMPORT_MAPPED",
    ));
}

fn dropped(report: &mut BoundedReport, path: String, construct: &str, code: &str) {
    report.push(entry(path, construct, Disposition::Dropped, code));
}

fn skipped_tree(report: &mut BoundedReport, value: &Value, path: &str, code: &str) {
    if report.overflow() {
        return;
    }
    dropped(report, path.into(), "construct", code);
    skipped_children(report, value, path, code);
}

fn skipped_children(report: &mut BoundedReport, value: &Value, path: &str, code: &str) {
    if report.overflow() {
        return;
    }
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if report.overflow() {
                    break;
                }
                skipped_tree(report, item, &format!("{path}/{index}"), code);
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                if report.overflow() {
                    break;
                }
                let key = key.replace('~', "~0").replace('/', "~1");
                skipped_tree(report, item, &format!("{path}/{key}"), code);
            }
        }
        _ => {}
    }
}

fn unknown(report: &mut BoundedReport, value: &Map<String, Value>, path: &str, allowed: &[&str]) {
    if report.overflow() {
        return;
    }
    for (key, item) in value {
        if report.overflow() {
            break;
        }
        if !allowed.contains(&key.as_str()) {
            let key = key.replace('~', "~0").replace('/', "~1");
            skipped_tree(
                report,
                item,
                &format!("{path}/{key}"),
                "DBT_CONSTRUCT_UNSUPPORTED",
            );
        }
    }
}

fn type_of(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "int" | "integer" | "bigint" | "smallint" => Some("Int"),
        "float" | "double" | "real" => Some("Float"),
        "text" | "string" | "varchar" => Some("Text"),
        "bool" | "boolean" => Some("Bool"),
        "date" => Some("Date"),
        "datetime" | "timestamp" => Some("DateTime"),
        "json" | "jsonb" => Some("Json"),
        _ => None,
    }
}

fn metric_agg(name: &str) -> Option<(AggFunc, Aggregation, OnEmpty)> {
    Some(match name {
        "count" => (AggFunc::Count, Aggregation::Additive, OnEmpty::Zero),
        "count_distinct" => (
            AggFunc::CountDistinct,
            Aggregation::NonAdditive,
            OnEmpty::Zero,
        ),
        "sum" => (AggFunc::Sum, Aggregation::Additive, OnEmpty::Null),
        "average" => (AggFunc::Avg, Aggregation::NonAdditive, OnEmpty::Null),
        "min" => (AggFunc::Min, Aggregation::NonAdditive, OnEmpty::Null),
        "max" => (AggFunc::Max, Aggregation::NonAdditive, OnEmpty::Null),
        _ => return None,
    })
}

fn metric_type_allowed(func: AggFunc, value_type: &str) -> bool {
    match func {
        AggFunc::Sum | AggFunc::Avg => matches!(value_type, "Int" | "Float"),
        AggFunc::Min | AggFunc::Max => value_type != "Bool",
        _ => true,
    }
}

fn direct_name(value: &Value) -> Option<&str> {
    let name = value.as_str()?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(name)
}

fn checked_description(object: &Map<String, Value>) -> Result<Option<String>, Error> {
    match object.get("description") {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(error(
            ErrorKind::Invalid,
            "INTERCHANGE_DOCUMENT_INVALID",
            "dbt description must be a string",
        )),
    }
}

pub fn import(
    parsed: &Preflight,
    bindings: &BTreeMap<String, String>,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Import, ImportFailure> {
    let mut report = BoundedReport::new(LossReport {
        format: Format::Dbt112.as_wire().into(),
        format_version: "1.12".into(),
        source_digest: parsed.digest.clone(),
        losses: Vec::new(),
    });
    if parsed.format != Format::Dbt112 {
        return Err(failure(
            error(
                ErrorKind::UnsupportedFormat,
                "INTERCHANGE_FORMAT_UNSUPPORTED",
                "dbt import expects dbt_1_12",
            ),
            report,
        ));
    }
    let Some(root) = parsed.document.as_object() else {
        return Err(failure(
            error(
                ErrorKind::Invalid,
                "INTERCHANGE_DOCUMENT_INVALID",
                "dbt document must be a mapping",
            ),
            report,
        ));
    };
    if root.contains_key("semantic_models")
        || root.get("version").and_then(Value::as_u64) != Some(2)
    {
        return Err(failure(
            error(
                ErrorKind::UnsupportedVersion,
                "INTERCHANGE_DBT_LAYOUT_UNSUPPORTED",
                "dbt 1.12 model-embedded version 2 YAML is required",
            ),
            report,
        ));
    }
    let Some(models) = root
        .get("models")
        .and_then(Value::as_array)
        .filter(|m| !m.is_empty())
    else {
        return Err(failure(
            error(
                ErrorKind::Invalid,
                "INTERCHANGE_DOCUMENT_INVALID",
                "dbt models are required",
            ),
            report,
        ));
    };
    mapped(&mut report, "/version".into(), "version");
    mapped(&mut report, "/models".into(), "models");
    unknown(&mut report, root, "", &["version", "models", "metrics"]);
    let first_name = models[0]["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DOCUMENT_INVALID",
                    "dbt model name is required",
                ),
                report.clone(),
            )
        })?;
    let mut definition = OntologyDef {
        namespace: first_name.into(),
        version: "1".into(),
        ..OntologyDef::default()
    };
    let mut seen_models = BTreeSet::new();
    let mut seen_metrics = BTreeSet::new();
    let mut seen_dimensions = BTreeSet::new();
    let mut expanded_dimension_bytes = 0;
    struct PendingForeign {
        mapping_idx: usize,
        src_class: String,
        column: String,
        entity_name: Option<String>,
        path: String,
    }
    let mut pending_foreign: Vec<PendingForeign> = Vec::new();
    let mut model_info: Vec<(String, String, String, String, Option<String>)> = Vec::new(); // (model_name, class_name, source, physical_type, single_pk)
    for (model_index, model) in models.iter().enumerate() {
        let path = format!("/models/{model_index}");
        let Some(object) = model.as_object() else {
            return Err(failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DOCUMENT_INVALID",
                    "dbt model must be a mapping",
                ),
                report,
            ));
        };
        let Some(model_name) = object.get("name").and_then(direct_name) else {
            return Err(failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DOCUMENT_INVALID",
                    "dbt model name must be a direct identifier",
                ),
                report,
            ));
        };
        if !seen_models.insert(model_name) {
            return Err(failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DUPLICATE_NAME",
                    "dbt model names must be unique",
                ),
                report,
            ));
        }
        let semantic = object.get("semantic_model");
        let class_name = match semantic {
            Some(Value::Bool(true)) => model_name,
            Some(Value::Object(map))
                if map.get("enabled").and_then(Value::as_bool) != Some(false) =>
            {
                if map.get("enabled").is_some_and(|value| !value.is_boolean()) {
                    return Err(failure(
                        error(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "dbt semantic enabled must be boolean",
                        ),
                        report,
                    ));
                }
                match map.get("name") {
                    None => model_name,
                    Some(value) => direct_name(value).ok_or_else(|| {
                        failure(
                            error(
                                ErrorKind::Invalid,
                                "INTERCHANGE_DOCUMENT_INVALID",
                                "dbt semantic name must be a direct identifier",
                            ),
                            report.clone(),
                        )
                    })?,
                }
            }
            _ => {
                dropped(
                    &mut report,
                    format!("{path}/semantic_model"),
                    "semantic_model",
                    "DBT_MODEL_DISABLED_OR_ABSENT",
                );
                skipped_children(&mut report, model, &path, "DBT_MODEL_DISABLED_OR_ABSENT");
                continue;
            }
        };
        if definition.classes.contains_key(class_name) {
            return Err(failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DUPLICATE_NAME",
                    "dbt semantic model names must be unique",
                ),
                report,
            ));
        }
        let binding = bindings.get(model_name).filter(|s| !s.is_empty());
        if binding.is_none() {
            report.push(entry(
                format!("{path}/source_binding"),
                "source_binding",
                Disposition::Unsupported,
                "SOURCE_BINDING_REQUIRED",
            ));
        }
        let Some(columns) = object.get("columns").and_then(Value::as_array) else {
            return Err(failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DOCUMENT_INVALID",
                    "dbt model columns are required",
                ),
                report,
            ));
        };
        let description =
            checked_description(object).map_err(|error| failure(error, report.clone()))?;
        let mut class = ClassDef {
            name: class_name.into(),
            description,
            ..ClassDef::default()
        };
        let mut mapping = MappingEntry {
            source: binding.cloned().unwrap_or_default(),
            physical_type: model_name.into(),
            class: class_name.into(),
            ..MappingEntry::default()
        };
        let mut column_names = BTreeSet::new();
        let mut mapped_columns = BTreeSet::new();
        let mut dimensions = Vec::new();
        for (column_index, column) in columns.iter().enumerate() {
            let column_path = format!("{path}/columns/{column_index}");
            let Some(column) = column.as_object() else {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DOCUMENT_INVALID",
                        "dbt column must be a mapping",
                    ),
                    report,
                ));
            };
            let Some(name) = column.get("name").and_then(direct_name) else {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DOCUMENT_INVALID",
                        "dbt column name must be a direct identifier",
                    ),
                    report,
                ));
            };
            if !column_names.insert(name) {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DUPLICATE_NAME",
                        "dbt column names must be unique",
                    ),
                    report,
                ));
            }
            let Some(value_type) = column
                .get("data_type")
                .and_then(Value::as_str)
                .and_then(type_of)
            else {
                if let Some(data_type) = column.get("data_type") {
                    skipped_tree(
                        &mut report,
                        data_type,
                        &format!("{column_path}/data_type"),
                        "DBT_DATA_TYPE_UNSUPPORTED",
                    );
                }
                for (key, value) in column
                    .iter()
                    .filter(|(key, _)| key.as_str() != "name" && key.as_str() != "data_type")
                {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    skipped_tree(
                        &mut report,
                        value,
                        &format!("{column_path}/{key}"),
                        "DBT_COLUMN_CONSTRUCT_UNMAPPED",
                    );
                }
                continue;
            };
            let property = PropertyDef {
                name: name.into(),
                value_type: value_type.into(),
                ..PropertyDef::default()
            };
            if let Some(previous) = definition.property_defs.get(name) {
                if previous != &property {
                    return Err(failure(
                        error(
                            ErrorKind::Invalid,
                            "INTERCHANGE_PROPERTY_TYPE_CONFLICT",
                            "shared dbt column name has conflicting types",
                        ),
                        report,
                    ));
                }
            } else {
                definition.property_defs.insert(name.into(), property);
            }
            class.properties.push(name.into());
            mapped_columns.insert(name);
            mapped(&mut report, column_path.clone(), "column");
            if let Some(entity) = column.get("entity") {
                if entity["type"] == "primary" {
                    mapping.identity.push(name.into());
                    mapped(&mut report, format!("{column_path}/entity"), "entity");
                    if let Some(entity) = entity.as_object() {
                        unknown(
                            &mut report,
                            entity,
                            &format!("{column_path}/entity"),
                            &["type"],
                        );
                    }
                } else if entity["type"] == "foreign" {
                    let entity_name = match entity.get("name") {
                        None => None,
                        Some(v) => Some(
                            direct_name(v)
                                .ok_or_else(|| {
                                    failure(
                                        error(
                                            ErrorKind::Invalid,
                                            "INTERCHANGE_DOCUMENT_INVALID",
                                            "dbt foreign entity name must be a direct identifier",
                                        ),
                                        report.clone(),
                                    )
                                })?
                                .to_owned(),
                        ),
                    };
                    pending_foreign.push(PendingForeign {
                        mapping_idx: definition.mappings.len(),
                        src_class: class_name.into(),
                        column: name.into(),
                        entity_name,
                        path: format!("{column_path}/entity"),
                    });
                    if let Some(entity) = entity.as_object() {
                        unknown(
                            &mut report,
                            entity,
                            &format!("{column_path}/entity"),
                            &["type", "name"],
                        );
                    }
                } else {
                    skipped_tree(
                        &mut report,
                        entity,
                        &format!("{column_path}/entity"),
                        "DBT_ENTITY_TYPE_UNSUPPORTED",
                    );
                }
            }
            if let Some(dimension) = column.get("dimension") {
                if dimension["type"] == "categorical" && dimension.get("expr").is_none() {
                    let id = match dimension.get("name") {
                        None => name,
                        Some(value) => direct_name(value).ok_or_else(|| {
                            failure(
                                error(
                                    ErrorKind::Invalid,
                                    "INTERCHANGE_DOCUMENT_INVALID",
                                    "dbt dimension name must be a direct identifier",
                                ),
                                report.clone(),
                            )
                        })?,
                    };
                    if !seen_dimensions.insert(id.to_owned()) {
                        return Err(failure(
                            error(
                                ErrorKind::Invalid,
                                "INTERCHANGE_DUPLICATE_NAME",
                                "dbt dimension names must be unique",
                            ),
                            report,
                        ));
                    }
                    definition.dimensions.push(DimensionDef {
                        id: id.into(),
                        name: id.into(),
                        aliases: Vec::new(),
                        description: None,
                        property: SemanticRef::Property {
                            class: class_name.into(),
                            property: name.into(),
                        },
                        levels: Vec::new(),
                        unit: None,
                        evidence_refs: Vec::new(),
                        status: DefinitionStatus::Draft,
                    });
                    dimensions.push(id.to_owned());
                    mapped(&mut report, format!("{column_path}/dimension"), "dimension");
                    if let Some(dimension) = dimension.as_object() {
                        unknown(
                            &mut report,
                            dimension,
                            &format!("{column_path}/dimension"),
                            &["type", "name"],
                        );
                    }
                } else {
                    skipped_tree(
                        &mut report,
                        dimension,
                        &format!("{column_path}/dimension"),
                        "DBT_DIMENSION_UNSUPPORTED",
                    );
                }
            }
            unknown(
                &mut report,
                column,
                &column_path,
                &["name", "data_type", "entity", "dimension"],
            );
        }
        if object.contains_key("metrics") {
            let Some(metrics) = object.get("metrics").and_then(Value::as_array) else {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DOCUMENT_INVALID",
                        "dbt model metrics must be a list",
                    ),
                    report,
                ));
            };
            for (metric_index, metric) in metrics.iter().enumerate() {
                let metric_path = format!("{path}/metrics/{metric_index}");
                let Some(metric) = metric.as_object() else {
                    return Err(failure(
                        error(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "dbt metric must be a mapping",
                        ),
                        report,
                    ));
                };
                let Some(id) = metric.get("name").and_then(direct_name) else {
                    return Err(failure(
                        error(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "dbt metric name must be a direct identifier",
                        ),
                        report,
                    ));
                };
                if !seen_metrics.insert(id.to_owned()) {
                    return Err(failure(
                        error(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DUPLICATE_NAME",
                            "dbt metric names must be unique",
                        ),
                        report,
                    ));
                }
                let expression = metric.get("expr").and_then(direct_name);
                let agg = metric
                    .get("agg")
                    .and_then(Value::as_str)
                    .and_then(metric_agg);
                if metric.get("type").and_then(Value::as_str) != Some("simple")
                    || expression.is_none()
                    || agg.is_none()
                    || !mapped_columns.contains(expression.unwrap_or(""))
                    || metric.contains_key("filter")
                    || metric.contains_key("time_granularity")
                    || metric.contains_key("agg_time_dimension")
                {
                    dropped(
                        &mut report,
                        metric_path.clone(),
                        "metric",
                        "DBT_METRIC_UNSUPPORTED",
                    );
                    skipped_children(
                        &mut report,
                        &Value::Object(metric.clone()),
                        &metric_path,
                        "DBT_METRIC_UNSUPPORTED",
                    );
                    continue;
                }
                let expr = expression.expect("checked above");
                let (func, aggregation, on_empty) = agg.expect("checked above");
                if !metric_type_allowed(func, &definition.property_defs[expr].value_type) {
                    dropped(
                        &mut report,
                        metric_path.clone(),
                        "metric",
                        "DBT_METRIC_UNSUPPORTED",
                    );
                    skipped_children(
                        &mut report,
                        &Value::Object(metric.clone()),
                        &metric_path,
                        "DBT_METRIC_UNSUPPORTED",
                    );
                    continue;
                }
                let description =
                    checked_description(metric).map_err(|error| failure(error, report.clone()))?;
                budget_dimension_refs(
                    &mut expanded_dimension_bytes,
                    dimensions.iter().map(String::as_str),
                    &report,
                )?;
                definition.metrics.push(MetricDef {
                    id: id.into(),
                    name: id.into(),
                    aliases: Vec::new(),
                    description,
                    expression: MetricExpr::Agg {
                        func,
                        arg: Box::new(MetricExpr::Property {
                            class: class_name.into(),
                            property: expr.into(),
                        }),
                        filter: None,
                    },
                    grain: vec![SemanticRef::Class(class_name.into())],
                    dimensions: dimensions.clone(),
                    filters: Vec::new(),
                    unit: None,
                    aggregation: Some(aggregation),
                    time: None,
                    on_empty: Some(on_empty),
                    evidence_refs: Vec::new(),
                    certification: None,
                    status: DefinitionStatus::Draft,
                });
                mapped(&mut report, metric_path.clone(), "metric");
                unknown(
                    &mut report,
                    metric,
                    &metric_path,
                    &["name", "type", "agg", "expr", "description"],
                );
            }
        }
        if object.contains_key("agg_time_dimension")
            || object.contains_key("derived_semantics")
            || object.contains_key("primary_entity")
        {
            for key in ["agg_time_dimension", "derived_semantics", "primary_entity"] {
                if object.contains_key(key) {
                    if let Some(value) = object.get(key) {
                        skipped_tree(
                            &mut report,
                            value,
                            &format!("{path}/{key}"),
                            "DBT_SEMANTICS_UNSUPPORTED",
                        );
                    }
                }
            }
        }
        if let Some(Value::Object(semantic)) = semantic {
            unknown(
                &mut report,
                semantic,
                &format!("{path}/semantic_model"),
                &["name", "enabled"],
            );
        }
        unknown(
            &mut report,
            object,
            &path,
            &[
                "name",
                "description",
                "semantic_model",
                "columns",
                "metrics",
                "agg_time_dimension",
                "derived_semantics",
                "primary_entity",
            ],
        );
        let single_pk = (mapping.identity.len() == 1).then(|| mapping.identity[0].clone());
        model_info.push((
            model_name.into(),
            class_name.into(),
            mapping.source.clone(),
            mapping.physical_type.clone(),
            single_pk,
        ));
        definition.classes.insert(class_name.into(), class);
        definition.mappings.push(mapping);
        mapped(&mut report, path, "semantic_model");
    }
    // Resolve dbt foreign entities unambiguously against single-PK models.
    let mut emitted_link_names: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for fk in pending_foreign {
        let matches: Vec<_> = model_info
            .iter()
            .filter_map(|(t_model, t_class, t_source, t_phys, t_pk)| {
                let pk = t_pk.as_deref()?;
                let matched = match fk.entity_name.as_deref() {
                    Some(ename) => t_model == ename || t_class == ename,
                    None => t_class != &fk.src_class && pk == fk.column,
                };
                matched.then_some((t_class, t_source, t_phys, pk))
            })
            .collect();
        if matches.len() == 1 {
            let (t_class, t_source, t_phys, t_pk) = matches[0];
            let mut link_name = fk.entity_name.clone().unwrap_or_else(|| fk.column.clone());
            let seen_links = emitted_link_names.entry(fk.mapping_idx).or_default();
            if !seen_links.insert(link_name.clone()) {
                let disambig = format!("{link_name}_{}", fk.column);
                if seen_links.insert(disambig.clone()) {
                    link_name = disambig;
                } else {
                    dropped(
                        &mut report,
                        fk.path,
                        "entity",
                        "DBT_FOREIGN_ENTITY_DUPLICATE",
                    );
                    continue;
                }
            }
            definition.mappings[fk.mapping_idx].links.push(LinkDef {
                name: link_name.clone(),
                column: fk.column,
                target_source: t_source.clone(),
                target_type: t_phys.clone(),
                target_column: t_pk.to_string(),
                dangling_policy: None,
                extra: Default::default(),
            });
            let rel_key = (link_name.clone(), Some(fk.src_class.clone()));
            if !definition.relationships.contains_key(&rel_key) {
                definition.relationships.insert(
                    rel_key,
                    RelDef {
                        name: link_name,
                        domain: Some(fk.src_class),
                        range: Some(t_class.clone()),
                        cardinality: Some(Cardinality::ManyToOne),
                        max_count: None,
                        dangling_policy: None,
                        extra: Default::default(),
                    },
                );
            }
            mapped(&mut report, fk.path, "entity");
        } else {
            dropped(
                &mut report,
                fk.path,
                "entity",
                "DBT_FOREIGN_ENTITY_UNRESOLVED",
            );
        }
    }
    if let Some(top_level_metrics) = root.get("metrics") {
        let Some(metrics) = top_level_metrics.as_array() else {
            return Err(failure(
                error(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DOCUMENT_INVALID",
                    "dbt metrics must be a list",
                ),
                report,
            ));
        };
        mapped(&mut report, "/metrics".into(), "metrics");
        for (index, metric) in metrics.iter().enumerate() {
            let path = format!("/metrics/{index}");
            let Some(metric) = metric.as_object() else {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DOCUMENT_INVALID",
                        "dbt metric must be a mapping",
                    ),
                    report,
                ));
            };
            let Some(id) = metric.get("name").and_then(direct_name) else {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DOCUMENT_INVALID",
                        "dbt metric name must be a direct identifier",
                    ),
                    report,
                ));
            };
            if !seen_metrics.insert(id.to_owned()) {
                return Err(failure(
                    error(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DUPLICATE_NAME",
                        "dbt metric names must be unique",
                    ),
                    report,
                ));
            }
            let expression = metric.get("expr").and_then(direct_name);
            let aggregation = metric
                .get("agg")
                .and_then(Value::as_str)
                .and_then(metric_agg);
            let candidates: Vec<_> = expression.map_or_else(Vec::new, |property| {
                definition
                    .classes
                    .iter()
                    .filter(|(_, class)| class.properties.iter().any(|name| name == property))
                    .map(|(name, _)| name.clone())
                    .collect()
            });
            if metric.get("type").and_then(Value::as_str) != Some("simple")
                || expression.is_none()
                || aggregation.is_none()
                || candidates.len() != 1
                || metric.contains_key("filter")
                || metric.contains_key("time_granularity")
                || metric.contains_key("agg_time_dimension")
            {
                dropped(
                    &mut report,
                    path.clone(),
                    "metric",
                    "DBT_METRIC_UNSUPPORTED",
                );
                skipped_children(
                    &mut report,
                    &Value::Object(metric.clone()),
                    &path,
                    "DBT_METRIC_UNSUPPORTED",
                );
                continue;
            }
            let class = &candidates[0];
            let property = expression.expect("checked above");
            let (func, aggregation, on_empty) = aggregation.expect("checked above");
            if !metric_type_allowed(func, &definition.property_defs[property].value_type) {
                dropped(
                    &mut report,
                    path.clone(),
                    "metric",
                    "DBT_METRIC_UNSUPPORTED",
                );
                skipped_children(
                    &mut report,
                    &Value::Object(metric.clone()),
                    &path,
                    "DBT_METRIC_UNSUPPORTED",
                );
                continue;
            }
            let description =
                checked_description(metric).map_err(|error| failure(error, report.clone()))?;
            let dimension_refs: Vec<_> = definition
                .dimensions
                .iter()
                .filter(|dimension| {
                    matches!(&dimension.property,
                    SemanticRef::Property { class: owner, .. } if owner == class)
                })
                .map(|dimension| dimension.id.as_str())
                .collect();
            budget_dimension_refs(
                &mut expanded_dimension_bytes,
                dimension_refs.iter().copied(),
                &report,
            )?;
            let dimensions = dimension_refs.into_iter().map(str::to_owned).collect();
            definition.metrics.push(MetricDef {
                id: id.into(),
                name: id.into(),
                aliases: Vec::new(),
                description,
                expression: MetricExpr::Agg {
                    func,
                    arg: Box::new(MetricExpr::Property {
                        class: class.clone(),
                        property: property.into(),
                    }),
                    filter: None,
                },
                grain: vec![SemanticRef::Class(class.clone())],
                dimensions,
                filters: Vec::new(),
                unit: None,
                aggregation: Some(aggregation),
                time: None,
                on_empty: Some(on_empty),
                evidence_refs: Vec::new(),
                certification: None,
                status: DefinitionStatus::Draft,
            });
            mapped(&mut report, path.clone(), "metric");
            unknown(
                &mut report,
                metric,
                &path,
                &["name", "type", "agg", "expr", "description"],
            );
        }
    }
    if report.overflow() {
        return Err(failure(
            error(
                ErrorKind::TooLarge,
                "INTERCHANGE_OUTPUT_TOO_LARGE",
                "conversion output exceeds byte limit",
            ),
            report,
        ));
    }
    report.sort();
    if let Err(error) = bounded_json(report.report()) {
        return Err(failure(error, report));
    }
    if let Err(error) = report.check(allow_approximation, allow_drop) {
        return Err(failure(error, report));
    }
    if definition.classes.is_empty() || definition.validate().is_err() {
        return Err(failure(
            error(
                ErrorKind::Invalid,
                "INTERCHANGE_CANDIDATE_INVALID",
                "converted dbt ontology is invalid",
            ),
            report,
        ));
    }
    super::check_import_mapping_keys(&definition)
        .map_err(|error| failure(error, report.clone()))?;
    bounded_json(&LosslessPropertyMap(&definition.to_property_map()))
        .map_err(|error| failure(error, report.clone()))?;
    Ok(Import {
        definition,
        report: report.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbt_semantic_name_never_falls_back_from_jinja() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: {name: "{{ env_var('SECRET') }}"}
    columns:
      - {name: id, data_type: integer}
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        let error = import(&parsed, &bindings, true, true).unwrap_err();
        assert_eq!(error.error.code, "INTERCHANGE_DOCUMENT_INVALID");
    }

    #[test]
    fn dbt_named_primary_entity_reports_unmapped_name() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - name: id
        data_type: integer
        entity: {type: primary, name: customer}
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        let error = import(&parsed, &bindings, false, false).unwrap_err();
        assert_eq!(error.error.code, "INTERCHANGE_LOSS_REFUSED");
        assert!(error
            .report
            .losses
            .iter()
            .any(|entry| entry.path == "/models/0/columns/0/entity/name"
                && entry.disposition == Disposition::Dropped));
    }

    #[test]
    fn metric_on_dropped_column_is_reported_as_loss() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - {name: amount, data_type: unsupported_geography}
    metrics:
      - {name: revenue, type: simple, agg: sum, expr: amount}
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        let error = import(&parsed, &bindings, false, false).unwrap_err();
        assert_eq!(error.error.code, "INTERCHANGE_LOSS_REFUSED");
        assert!(error
            .report
            .losses
            .iter()
            .any(|entry| entry.reason_code == "DBT_DATA_TYPE_UNSUPPORTED"));
        assert!(error
            .report
            .losses
            .iter()
            .any(|entry| entry.reason_code == "DBT_METRIC_UNSUPPORTED"));
    }

    #[test]
    fn top_level_metric_with_ambiguous_column_is_not_assigned_to_a_random_model() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - {name: id, data_type: integer}
  - name: customers
    semantic_model: true
    columns:
      - {name: id, data_type: integer}
metrics:
  - {name: count_id, type: simple, agg: count, expr: id}
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([
            ("orders".into(), "source".into()),
            ("customers".into(), "source".into()),
        ]);
        let failure = import(&parsed, &bindings, false, false).unwrap_err();
        assert_eq!(failure.error.code, "INTERCHANGE_LOSS_REFUSED");
        assert!(failure.report.losses.iter().any(
            |entry| entry.path == "/metrics/0" && entry.reason_code == "DBT_METRIC_UNSUPPORTED"
        ));
    }

    #[test]
    fn unsupported_column_type_still_reports_nested_declarations() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - name: location
        data_type: geography
        entity: {type: primary}
        dimension: {type: categorical}
        custom_flag: secret
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        let failure = import(&parsed, &bindings, false, false).unwrap_err();
        for path in [
            "/models/0/columns/0/data_type",
            "/models/0/columns/0/entity",
            "/models/0/columns/0/dimension",
            "/models/0/columns/0/custom_flag",
        ] {
            assert!(
                failure.report.losses.iter().any(|entry| entry.path == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn model_metric_wrong_shape_is_not_silently_ignored() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - {name: id, data_type: integer}
    metrics: {name: count_id, type: simple, agg: count, expr: id}
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        assert!(import(&parsed, &bindings, false, false).is_err());
    }

    #[test]
    fn optional_descriptions_reject_wrong_types_at_every_level() {
        // Git checks this fixture out with CRLF on Windows. Normalize before
        // inserting fields so each case actually exercises the validator.
        let baseline =
            include_str!("../../tests/fixtures/dbt-1.12-model-embedded.yml").replace("\r\n", "\n");
        let model = baseline.replace(
            "semantic_model: true",
            "semantic_model: true\n    description: [secret]",
        );
        let top_metric = baseline.replace(
            "    expr: id\n",
            "    expr: id\n    description: [secret]\n",
        );
        let local = baseline
            .replace("metrics:\n  - name", "    metrics:\n      - name")
            .replace("    type: simple", "        type: simple")
            .replace("    agg: count", "        agg: count")
            .replace("    expr: id", "        expr: id")
            + "        description: [secret]\n";
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        for document in [model, top_metric, local] {
            assert!(document.contains("description: [secret]"));
            let parsed = super::super::preflight_import(Format::Dbt112, &document).unwrap();
            assert!(
                import(&parsed, &bindings, false, false).is_err(),
                "accepted wrong description type: {document}"
            );
        }
    }

    #[test]
    fn disabled_model_still_reports_all_nested_constructs() {
        let parsed = super::super::preflight_import(
            Format::Dbt112,
            r#"version: 2
models:
  - name: orders
    semantic_model: false
    description: disabled
    columns:
      - {name: id, data_type: integer}
    metrics:
      - {name: count_id, type: simple, agg: count, expr: id}
    custom_meta: secret
  - name: customers
    semantic_model: true
    columns:
      - {name: id, data_type: integer}
"#,
        )
        .unwrap();
        let bindings = BTreeMap::from([
            ("orders".into(), "source".into()),
            ("customers".into(), "source".into()),
        ]);
        let failure = import(&parsed, &bindings, false, false).unwrap_err();
        for path in [
            "/models/0/semantic_model",
            "/models/0/description",
            "/models/0/columns/0",
            "/models/0/metrics/0",
            "/models/0/custom_meta",
        ] {
            assert!(
                failure.report.losses.iter().any(|entry| entry.path == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn dbt_import_seeded_mutations_never_panic() {
        let base = b"version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - {name: id, data_type: integer}\n";
        let bindings = BTreeMap::from([("orders".into(), "source".into())]);
        let mut state = 0x5eed_db71_1234_5678_u64;
        for _ in 0..1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut mutated = base.to_vec();
            let index = state as usize % mutated.len();
            mutated[index] = (state >> 24) as u8;
            let document = String::from_utf8_lossy(&mutated);
            if let Ok(parsed) = super::super::preflight_import(Format::Dbt112, &document) {
                let _ = import(&parsed, &bindings, false, false);
            }
        }
    }

    #[test]
    fn p12_dbt_import_resolves_foreign_entity_and_rejects_unresolved() {
        let doc = r#"version: 2
models:
  - name: customers
    semantic_model: true
    columns:
      - name: customer_id
        data_type: integer
        entity: {type: primary}
  - name: orders
    semantic_model: true
    columns:
      - name: order_id
        data_type: integer
        entity: {type: primary}
      - name: customer_id
        data_type: integer
        entity: {type: foreign, name: customers}
"#;
        let parsed = super::super::preflight_import(Format::Dbt112, doc).unwrap();
        let bindings = BTreeMap::from([
            ("customers".into(), "pg".into()),
            ("orders".into(), "pg".into()),
        ]);
        let imp = import(&parsed, &bindings, false, false).unwrap();
        let orders_map = imp
            .definition
            .mappings
            .iter()
            .find(|m| m.class == "orders")
            .unwrap();
        assert_eq!(orders_map.links.len(), 1);
        assert_eq!(orders_map.links[0].target_type, "customers");
        assert_eq!(orders_map.links[0].target_column, "customer_id");
        assert!(imp
            .definition
            .relationship("customers", Some("orders"))
            .is_some());

        let bad_doc = r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - name: order_id
        data_type: integer
        entity: {type: primary}
      - name: ghost_id
        data_type: integer
        entity: {type: foreign, name: ghosts}
"#;
        let parsed_bad = super::super::preflight_import(Format::Dbt112, bad_doc).unwrap();
        let err = import(&parsed_bad, &bindings, false, false).unwrap_err();
        assert!(err
            .report
            .losses
            .iter()
            .any(|l| l.reason_code == "DBT_FOREIGN_ENTITY_UNRESOLVED"));
    }

    #[test]
    fn p12_dbt_export_reports_aikoql_extensions_and_round_trips_model() {
        let mut def = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..Default::default()
        };
        def.classes.insert(
            "Order".into(),
            ClassDef {
                name: "Order".into(),
                properties: vec!["order_id".into(), "payload".into()],
                ..Default::default()
            },
        );
        def.property_defs.insert(
            "order_id".into(),
            PropertyDef {
                name: "order_id".into(),
                value_type: "Int".into(),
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
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "pg:orders".into(),
            class: "Order".into(),
            identity: vec!["order_id".into()],
            property_map: BTreeMap::from([
                ("order_id".into(), "order_id".into()),
                ("payload".into(), "payload".into()),
            ]),
            domain: Some("commerce".into()),
            storage: "cached".into(),
            ttl_secs: Some(120),
            ..Default::default()
        });
        let props = def.to_property_map();
        let err = export(&props, false, false).unwrap_err();
        assert_eq!(err.error.code, "INTERCHANGE_LOSS_REFUSED");
        let exp = export(&props, true, true).unwrap();
        let yaml = exp.document.as_str().unwrap();
        assert!(yaml.contains("orders"));
        assert!(yaml.contains("json"));
        let parsed = super::super::preflight_import(Format::Dbt112, yaml).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let reimp = import(&parsed, &bindings, false, false).unwrap();
        assert!(reimp.definition.classes.contains_key("orders"));
        assert_eq!(
            reimp.definition.property_defs["payload"].value_type,
            "Json"
        );
    }

    #[test]
    fn red_team_dbt_export_disambiguates_three_collisions_and_reports_constraints() {
        let mut def = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..Default::default()
        };
        for cls in ["OrderA", "OrderB", "OrderC"] {
            def.classes.insert(
                cls.into(),
                ClassDef {
                    name: cls.into(),
                    properties: vec!["id".into()],
                    parent: (cls == "OrderB").then(|| "OrderA".into()),
                    ..Default::default()
                },
            );
            def.mappings.push(MappingEntry {
                source: "pg".into(),
                physical_type: "pg:orders".into(),
                class: cls.into(),
                identity: vec!["id".into()],
                ..Default::default()
            });
        }
        def.property_defs.insert(
            "id".into(),
            PropertyDef {
                name: "id".into(),
                value_type: "Int".into(),
                required: true,
                unit: Some("count".into()),
                ..Default::default()
            },
        );
        let props = def.to_property_map();
        let err = export(&props, false, false).unwrap_err();
        assert_eq!(err.error.code, "INTERCHANGE_LOSS_REFUSED");
        let exp = export(&props, true, true).unwrap();
        let yaml = exp.document.as_str().unwrap();
        let parsed = super::super::preflight_import(Format::Dbt112, yaml).unwrap();
        let names: BTreeSet<&str> = parsed.document["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 3, "expected 3 unique model names: {names:?}");
        let paths: Vec<&str> = exp.report.losses.iter().map(|l| l.path.as_str()).collect();
        assert!(paths.iter().any(|p| p == &"/classes/OrderB/parent"));
        assert!(paths.iter().any(|p| p == &"/property_defs/id/metadata"));
    }

    #[test]
    fn red_team_dbt_import_does_not_match_generic_pk_and_disambiguates_links() {
        let doc = r#"version: 2
models:
  - name: customers
    semantic_model: true
    columns:
      - name: id
        data_type: integer
        entity: {type: primary}
  - name: orders
    semantic_model: true
    columns:
      - name: order_id
        data_type: integer
        entity: {type: primary}
      - name: billing_customer_id
        data_type: integer
        entity: {type: foreign, name: customers}
      - name: shipping_customer_id
        data_type: integer
        entity: {type: foreign, name: customers}
"#;
        let parsed = super::super::preflight_import(Format::Dbt112, doc).unwrap();
        let bindings = BTreeMap::from([
            ("customers".into(), "pg".into()),
            ("orders".into(), "pg".into()),
        ]);
        let imp = import(&parsed, &bindings, false, false).unwrap();
        let orders_map = imp
            .definition
            .mappings
            .iter()
            .find(|m| m.class == "orders")
            .unwrap();
        assert_eq!(orders_map.links.len(), 2);
        let link_names: BTreeSet<&str> =
            orders_map.links.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(link_names.len(), 2);

        let bad_pk = r#"version: 2
models:
  - name: products
    semantic_model: true
    columns:
      - name: id
        data_type: integer
        entity: {type: primary}
  - name: orders
    semantic_model: true
    columns:
      - name: order_id
        data_type: integer
        entity: {type: primary}
      - name: manager_id
        data_type: integer
        entity: {type: foreign, name: id}
"#;
        let parsed_bad = super::super::preflight_import(Format::Dbt112, bad_pk).unwrap();
        let err = import(&parsed_bad, &bindings, false, false).unwrap_err();
        assert!(err
            .report
            .losses
            .iter()
            .any(|l| l.reason_code == "DBT_FOREIGN_ENTITY_UNRESOLVED"));
    }
}

/// Export a fully readable `OntologyDef` to dbt 1.12 semantic-model YAML (P1-2).
pub fn export(
    properties: &aikoql_kernel::PropertyMap,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<super::ossie::Export, super::ossie::ExportFailure> {
    use super::ossie::{Export, ExportFailure};
    use super::{
        bounded_source_digest, Disposition, Error, ErrorKind, LossEntry, LossReport,
        LosslessPropertyMap, MAX_OUTPUT_BYTES,
    };
    let empty_report = || LossReport {
        format: Format::Dbt112.as_wire().into(),
        format_version: "1.12".into(),
        source_digest: String::new(),
        losses: vec![],
    };
    let digest = bounded_source_digest(&LosslessPropertyMap(properties)).map_err(|error| {
        ExportFailure {
            error,
            report: Box::new(empty_report()),
        }
    })?;
    super::check_stored_ontology_budget(properties).map_err(|error| ExportFailure {
        error,
        report: Box::new(empty_report()),
    })?;
    let def = OntologyDef::from_property_map(properties).map_err(|_| ExportFailure {
        error: Error {
            kind: ErrorKind::Invalid,
            code: "INTERCHANGE_ONTOLOGY_INVALID",
            message: "stored ontology is invalid",
        },
        report: Box::new(empty_report()),
    })?;
    let mut report = BoundedReport::new(LossReport {
        format: Format::Dbt112.as_wire().into(),
        format_version: "1.12".into(),
        source_digest: digest,
        losses: vec![],
    });
    let drop_ext = |report: &mut BoundedReport, path: String, construct: &str, explanation: &str| {
        report.push(LossEntry {
            path,
            construct: construct.into(),
            disposition: Disposition::Dropped,
            portable: false,
            reason_code: "AIKOQL_EXTENSION".into(),
            explanation: explanation.into(),
        });
    };
    let mut models = Vec::new();
    let mut seen_model_names = BTreeSet::new();
    let mut mapped_classes = BTreeSet::new();
    let mut mapped_rels = BTreeSet::new();
    for (idx, m) in def.mappings.iter().enumerate() {
        mapped_classes.insert(m.class.clone());
        let class = def.classes.get(&m.class);
        let raw_model_name = m
            .physical_type
            .split_once(':')
            .map(|(_, c)| c)
            .unwrap_or(&m.physical_type);
        let sanitized: String = raw_model_name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let mut model_name = if sanitized != raw_model_name {
            report.push(LossEntry {
                path: format!("/mappings/{idx}/physical_type"),
                construct: "model_name".into(),
                disposition: Disposition::Approximated,
                portable: false,
                reason_code: "DBT_MODEL_NAME_DISAMBIGUATED".into(),
                explanation: "model name sanitized to direct dbt identifier".into(),
            });
            sanitized
        } else {
            raw_model_name.to_string()
        };
        if !seen_model_names.insert(model_name.clone()) {
            let base = format!("{}_{}", m.source, model_name);
            let mut candidate = base.clone();
            let mut suffix = 2u32;
            while !seen_model_names.insert(candidate.clone()) {
                candidate = format!("{base}_{suffix}");
                suffix = suffix.saturating_add(1);
            }
            report.push(LossEntry {
                path: format!("/mappings/{idx}/physical_type"),
                construct: "model_name".into(),
                disposition: Disposition::Approximated,
                portable: false,
                reason_code: "DBT_MODEL_NAME_DISAMBIGUATED".into(),
                explanation: "duplicate physical model name disambiguated with unique suffix"
                    .into(),
            });
            model_name = candidate;
        }
        // Collect physical column names accurately from property_map, class properties, identity, and links.
        let mut col_to_prop: BTreeMap<String, String> = BTreeMap::new();
        for (phys, prop) in &m.property_map {
            col_to_prop.insert(phys.clone(), prop.clone());
            if phys != prop {
                report.push(LossEntry {
                    path: format!("/mappings/{idx}/property_map/{phys}"),
                    construct: "property_rename".into(),
                    disposition: Disposition::Approximated,
                    portable: false,
                    reason_code: "DBT_PROPERTY_RENAME_LOST".into(),
                    explanation: "dbt export emits physical column name without separate alias"
                        .into(),
                });
            }
        }
        let mapped_props: BTreeSet<&str> = m.property_map.values().map(String::as_str).collect();
        if let Some(c) = class {
            for prop in &c.properties {
                if !mapped_props.contains(prop.as_str()) {
                    col_to_prop
                        .entry(prop.clone())
                        .or_insert_with(|| prop.clone());
                }
            }
        }
        for id_col in &m.identity {
            col_to_prop
                .entry(id_col.clone())
                .or_insert_with(|| id_col.clone());
        }
        for l in &m.links {
            col_to_prop
                .entry(l.column.clone())
                .or_insert_with(|| l.column.clone());
            mapped_rels.insert((l.name.clone(), Some(m.class.clone())));
        }
        let mut columns = Vec::new();
        for (col, prop_name) in col_to_prop {
            let data_type = def
                .property_defs
                .get(&prop_name)
                .map(|p| match p.value_type.as_str() {
                    "Int" => "integer",
                    "Float" => "double",
                    "Bool" => "boolean",
                    "Date" => "date",
                    "DateTime" => "timestamp",
                    "Json" => "json",
                    _ => "varchar",
                })
                .unwrap_or("varchar");
            let mut c = serde_json::json!({"name": col, "data_type": data_type});
            if m.identity.contains(&col) {
                c["entity"] = serde_json::json!({"type": "primary"});
            } else if let Some(link) = m.links.iter().find(|l| l.column == col) {
                c["entity"] = serde_json::json!({"type": "foreign", "name": link.name});
                report.push(LossEntry {
                    path: format!("/mappings/{idx}/links/{}", link.name),
                    construct: "link".into(),
                    disposition: Disposition::Mapped,
                    portable: true,
                    reason_code: "DBT_FOREIGN_ENTITY".into(),
                    explanation: "link exported as dbt foreign entity".into(),
                });
                if link.dangling_policy.is_some() {
                    drop_ext(
                        &mut report,
                        format!("/mappings/{idx}/links/{}/dangling_policy", link.name),
                        "dangling_policy",
                        "dbt 1.12 YAML does not represent dangling_policy",
                    );
                }
            }
            columns.push(c);
        }
        let mut model = serde_json::json!({
            "name": model_name,
            "semantic_model": true,
            "columns": columns,
        });
        if let Some(desc) = class.and_then(|c| c.description.as_ref()) {
            model["description"] = serde_json::json!(desc);
        }
        models.push(model);
        report.push(LossEntry {
            path: format!("/mappings/{idx}"),
            construct: "model".into(),
            disposition: Disposition::Mapped,
            portable: true,
            reason_code: "DBT_MODEL".into(),
            explanation: "mapping exported as dbt semantic model".into(),
        });
        // Explicit honest loss accounting for AIKOQL-only mapping fields.
        if m.storage != "materialized" && !m.storage.is_empty() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/storage"),
                "storage",
                "dbt 1.12 YAML does not represent mapping storage mode",
            );
        }
        if m.ttl_secs.is_some() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/ttl_secs"),
                "ttl_secs",
                "dbt 1.12 YAML does not represent cache TTL",
            );
        }
        if m.watermark.is_some() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/watermark"),
                "watermark",
                "dbt 1.12 YAML does not represent watermark column",
            );
        }
        if m.allow_duplicates {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/allow_duplicates"),
                "allow_duplicates",
                "dbt 1.12 YAML does not represent allow_duplicates",
            );
        }
        if m.domain.is_some() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/domain"),
                "domain",
                "dbt 1.12 YAML does not represent domain metadata",
            );
        }
        if m.classification.is_some() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/classification"),
                "classification",
                "dbt 1.12 YAML does not represent classification metadata",
            );
        }
        if m.sensitivity.is_some() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/sensitivity"),
                "sensitivity",
                "dbt 1.12 YAML does not represent sensitivity metadata",
            );
        }
        if m.authority.is_some() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/authority"),
                "authority",
                "dbt 1.12 YAML does not represent authority metadata",
            );
        }
        for (a_idx, _) in m.asserts.iter().enumerate() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/asserts/{a_idx}"),
                "assert",
                "dbt 1.12 YAML does not represent multi-source assertions",
            );
        }
        if !m.extra.is_empty() {
            drop_ext(
                &mut report,
                format!("/mappings/{idx}/extra"),
                "extra",
                "dbt 1.12 YAML does not preserve mapping extension keys",
            );
        }
    }
    // Report unmapped classes, unmapped relationships, dangling_policy, constraints, and non-exported semantic sections.
    for (name, c) in &def.classes {
        if !mapped_classes.contains(name) {
            drop_ext(
                &mut report,
                format!("/classes/{name}"),
                "class",
                "unmapped class has no dbt semantic model mapping",
            );
        }
        if c.parent.is_some() {
            drop_ext(
                &mut report,
                format!("/classes/{name}/parent"),
                "inheritance",
                "dbt 1.12 YAML does not represent class inheritance",
            );
        }
        if c.domain.is_some() || c.classification.is_some() || c.sensitivity.is_some() {
            drop_ext(
                &mut report,
                format!("/classes/{name}/metadata"),
                "class_metadata",
                "dbt 1.12 YAML does not represent class governance metadata",
            );
        }
        if !c.extra.is_empty() {
            drop_ext(
                &mut report,
                format!("/classes/{name}/extra"),
                "extra",
                "dbt 1.12 YAML does not preserve class extension keys",
            );
        }
    }
    for (pname, pd) in &def.property_defs {
        if pd.required
            || pd.nullable
            || pd.unit.is_some()
            || pd.currency.is_some()
            || pd.currency_property.is_some()
            || pd.decimal.is_some()
            || pd.classification.is_some()
            || pd.sensitivity.is_some()
            || !pd.extra.is_empty()
        {
            drop_ext(
                &mut report,
                format!("/property_defs/{pname}/metadata"),
                "property_metadata",
                "dbt 1.12 YAML does not represent property constraints or governance metadata",
            );
        }
    }
    for (key, r) in &def.relationships {
        if !mapped_rels.contains(key) {
            drop_ext(
                &mut report,
                format!("/relationships/{}", r.name),
                "relationship",
                "relationship has no mapped foreign-key link for dbt export",
            );
        }
        if r.cardinality.is_some() || r.max_count.is_some() || !r.extra.is_empty() {
            drop_ext(
                &mut report,
                format!("/relationships/{}/constraints", r.name),
                "relationship_metadata",
                "dbt 1.12 YAML does not represent relationship cardinality, max_count, or extensions",
            );
        }
        if r.dangling_policy.is_some() {
            drop_ext(
                &mut report,
                format!("/relationships/{}/dangling_policy", r.name),
                "dangling_policy",
                "dbt 1.12 YAML does not represent dangling_policy",
            );
        }
    }
    for (idx, _) in def.crosswalks.iter().enumerate() {
        drop_ext(
            &mut report,
            format!("/crosswalks/{idx}"),
            "crosswalk",
            "dbt 1.12 YAML does not represent crosswalks",
        );
    }
    for (idx, _) in def.terms.iter().enumerate() {
        drop_ext(
            &mut report,
            format!("/terms/{idx}"),
            "term",
            "dbt 1.12 YAML export does not emit terms",
        );
    }
    for (idx, _) in def.rules.iter().enumerate() {
        drop_ext(
            &mut report,
            format!("/rules/{idx}"),
            "rule",
            "dbt 1.12 YAML export does not emit business rules",
        );
    }
    for (idx, _) in def.constraints.iter().enumerate() {
        drop_ext(
            &mut report,
            format!("/constraints/{idx}"),
            "constraint",
            "dbt 1.12 YAML export does not emit constraints",
        );
    }
    for (idx, _) in def.metrics.iter().enumerate() {
        drop_ext(
            &mut report,
            format!("/metrics/{idx}"),
            "metric",
            "dbt 1.12 YAML export does not emit metrics",
        );
    }
    for (idx, _) in def.dimensions.iter().enumerate() {
        drop_ext(
            &mut report,
            format!("/dimensions/{idx}"),
            "dimension",
            "dbt 1.12 YAML export does not emit dimensions",
        );
    }
    let root = serde_json::json!({
        "version": 2,
        "models": models,
    });
    let document = serde_saphyr::to_string(&root).map_err(|_| ExportFailure {
        error: Error {
            kind: ErrorKind::Invalid,
            code: "INTERCHANGE_EXPORT_FAILED",
            message: "failed to serialize dbt 1.12 YAML",
        },
        report: Box::new(report.clone().into()),
    })?;
    if document.len() > MAX_OUTPUT_BYTES {
        return Err(ExportFailure {
            error: Error {
                kind: ErrorKind::TooLarge,
                code: "INTERCHANGE_OUTPUT_TOO_LARGE",
                message: "dbt 1.12 YAML exceeds output limit",
            },
            report: Box::new(report.into()),
        });
    }
    if report.overflow() {
        return Err(ExportFailure {
            error: Error {
                kind: ErrorKind::TooLarge,
                code: "INTERCHANGE_OUTPUT_TOO_LARGE",
                message: "dbt 1.12 export loss report exceeds limit",
            },
            report: Box::new(report.into()),
        });
    }
    report.sort();
    report
        .check(allow_approximation, allow_drop)
        .map_err(|error| ExportFailure {
            error,
            report: Box::new(report.clone().into()),
        })?;
    Ok(Export {
        document: serde_json::Value::String(document),
        report: report.into(),
    })
}
