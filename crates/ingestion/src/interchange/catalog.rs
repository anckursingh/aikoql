//! DataHub & OpenMetadata JSON interchange adapters.
//!
//! Exports stored ontologies as deterministic DataHub dataset metadata snapshots
//! (`format: "datahub"`) or OpenMetadata Table Entity documents
//! (`format: "openmetadata"`), and imports either strictly as untrusted proposals.

use super::{
    bounded_json, bounded_source_digest, check_stored_ontology_budget, BoundedReport, Disposition,
    Error, ErrorKind, Format, LossEntry, LossReport, LosslessPropertyMap, Preflight,
};
use aikoql_kernel::knowledge::definitions::{
    ConstraintCheck, ConstraintDef, ConstraintSeverity, DefinitionStatus,
};
use aikoql_kernel::knowledge::kom::PropertyMap;
use aikoql_kernel::knowledge::ontology::{ClassDef, MappingEntry, OntologyDef, PropertyDef};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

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

fn loss_entry(
    path: String,
    construct: &str,
    disposition: Disposition,
    code: &str,
    explanation: &str,
) -> LossEntry {
    LossEntry {
        path,
        construct: construct.into(),
        disposition,
        portable: disposition == Disposition::Mapped,
        reason_code: code.into(),
        explanation: explanation.into(),
    }
}

fn fail_export(error: Error, report: LossReport) -> ExportFailure {
    ExportFailure {
        error,
        report: Box::new(report),
    }
}

fn fail_import(error: Error, report: LossReport) -> ImportFailure {
    ImportFailure {
        error,
        report: Box::new(report),
    }
}

fn to_datahub_type(value_type: &str) -> (&'static str, bool) {
    match value_type {
        "Text" => ("string", false),
        "Int" => ("int", false),
        "Float" => ("double", false),
        "Bool" => ("boolean", false),
        "Date" => ("date", false),
        "DateTime" => ("time", true),
        "Json" => ("record", true),
        _ => ("string", true),
    }
}

fn from_datahub_type(raw: &str) -> Option<(&'static str, bool)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "string" => Some(("Text", false)),
        "int" | "integer" | "long" | "number" => Some(("Int", false)),
        "double" | "float" | "decimal" => Some(("Float", false)),
        "boolean" | "bool" => Some(("Bool", false)),
        "date" => Some(("Date", false)),
        "time" | "timestamp" => Some(("DateTime", false)),
        "record" | "map" | "array" | "union" => Some(("Json", true)),
        _ => None,
    }
}

fn to_openmetadata_type(value_type: &str) -> (&'static str, bool) {
    match value_type {
        "Text" => ("STRING", false),
        "Int" => ("BIGINT", false),
        "Float" => ("DOUBLE", false),
        "Bool" => ("BOOLEAN", false),
        "Date" => ("DATE", false),
        "DateTime" => ("TIMESTAMP", false),
        "Json" => ("JSON", false),
        _ => ("STRING", true),
    }
}

fn from_openmetadata_type(raw: &str) -> Option<(&'static str, bool)> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "STRING" | "VARCHAR" | "CHAR" | "TEXT" | "CLOB" => Some(("Text", false)),
        "INT" | "BIGINT" | "SMALLINT" | "TINYINT" | "NUMBER" => Some(("Int", false)),
        "FLOAT" | "DOUBLE" | "DECIMAL" | "NUMERIC" => Some(("Float", false)),
        "BOOLEAN" => Some(("Bool", false)),
        "DATE" => Some(("Date", false)),
        "TIMESTAMP" | "DATETIME" | "TIMESTAMPZ" => Some(("DateTime", false)),
        "JSON" | "MAP" | "ARRAY" | "STRUCT" => Some(("Json", false)),
        _ => None,
    }
}

fn report_extensions(def: &OntologyDef, report: &mut BoundedReport) {
    for (section, count) in [
        ("relationships", def.relationships.len()),
        ("terms", def.terms.len()),
        ("rules", def.rules.len()),
        ("metrics", def.metrics.len()),
        ("dimensions", def.dimensions.len()),
        ("crosswalks", def.crosswalks.len()),
    ] {
        if count > 0 {
            report.push(loss_entry(
                format!("/{section}"),
                section,
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "AIKOQL semantic construct has no standard DataHub/OpenMetadata field",
            ));
        }
    }
    if !def.extra.is_empty() {
        report.push(loss_entry(
            "/extra".into(),
            "extra",
            Disposition::Dropped,
            "AIKOQL_EXTENSION",
            "unknown ontology extension fields have no catalog equivalent",
        ));
    }
}

/// Export a stored ontology as either DataHub (`Format::DataHub`) or
/// OpenMetadata (`Format::OpenMetadata`).
pub fn export(
    properties: &PropertyMap,
    format: Format,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Export, ExportFailure> {
    let version = match format {
        Format::DataHub => "datahub-dataset-v1",
        Format::OpenMetadata => "openmetadata-table-v1",
        _ => {
            return Err(fail_export(
                Error::new(
                    ErrorKind::UnsupportedFormat,
                    "INTERCHANGE_FORMAT_UNSUPPORTED",
                    "catalog export requires datahub or openmetadata format",
                ),
                LossReport {
                    format: format.as_wire().into(),
                    format_version: String::new(),
                    source_digest: String::new(),
                    losses: Vec::new(),
                },
            ));
        }
    };
    let source_digest = bounded_source_digest(&LosslessPropertyMap(properties)).map_err(|err| {
        fail_export(
            err,
            LossReport {
                format: format.as_wire().into(),
                format_version: version.into(),
                source_digest: String::new(),
                losses: Vec::new(),
            },
        )
    })?;
    check_stored_ontology_budget(properties).map_err(|err| {
        fail_export(
            err,
            LossReport {
                format: format.as_wire().into(),
                format_version: version.into(),
                source_digest: source_digest.clone(),
                losses: Vec::new(),
            },
        )
    })?;
    let mut report = BoundedReport::new(LossReport {
        format: format.as_wire().into(),
        format_version: version.into(),
        source_digest,
        losses: Vec::new(),
    });
    let def = OntologyDef::from_property_map(properties).map_err(|_| {
        fail_export(
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_ONTOLOGY_INVALID",
                "stored ontology cannot be decoded",
            ),
            report.clone().into(),
        )
    })?;

    let mut order: Vec<usize> = (0..def.mappings.len()).collect();
    order.sort_by(|&a, &b| {
        (&def.mappings[a].source, &def.mappings[a].physical_type)
            .cmp(&(&def.mappings[b].source, &def.mappings[b].physical_type))
    });

    let mut mapped_classes = BTreeSet::<&str>::new();
    let mut single_unique = BTreeSet::<(&str, &str)>::new();
    for (c_idx, c) in def.constraints.iter().enumerate() {
        match &c.check {
            ConstraintCheck::Unique { class, properties } if properties.len() == 1 => {
                single_unique.insert((class.as_str(), properties[0].as_str()));
            }
            _ => report.push(loss_entry(
                format!("/constraints/{c_idx}"),
                "constraint",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "constraint kind has no standard catalog equivalent",
            )),
        }
    }

    let document = match format {
        Format::DataHub => {
            let mut datasets = Vec::with_capacity(order.len());
            for idx in order {
                let m = &def.mappings[idx];
                mapped_classes.insert(m.class.as_str());
                let cls = def.classes.get(&m.class);
                let rev = m.physical_columns();
                let mut prop_entries = BTreeMap::<String, String>::new();
                if let Some(c) = cls {
                    for p in &c.properties {
                        let phys = rev.get(p).cloned().unwrap_or_else(|| p.clone());
                        prop_entries.insert(phys, p.clone());
                    }
                }
                for (phys, canon) in &m.property_map {
                    prop_entries
                        .entry(phys.clone())
                        .or_insert_with(|| canon.clone());
                }
                for pk in &m.identity {
                    prop_entries.entry(pk.clone()).or_insert_with(|| pk.clone());
                }
                let pk_set: BTreeSet<&str> = m.identity.iter().map(String::as_str).collect();
                let mut fields = Vec::with_capacity(prop_entries.len());
                for (phys, canon) in prop_entries {
                    let pdef = def.property_defs.get(&canon);
                    let vt = pdef.map(|p| p.value_type.as_str()).unwrap_or("Text");
                    let (dh_type, approx) = to_datahub_type(vt);
                    if approx {
                        report.push(loss_entry(
                            format!("/datasets/{}/fields/{phys}", m.physical_type),
                            "property_type",
                            Disposition::Approximated,
                            "DATAHUB_TYPE_APPROXIMATED",
                            "AIKOQL type approximated to DataHub schema field type",
                        ));
                    }
                    let nullable = pdef.map(|p| p.nullable).unwrap_or(true);
                    fields.push(json!({
                        "fieldPath": phys,
                        "nativeDataType": vt,
                        "type": dh_type,
                        "nullable": nullable,
                        "isPartOfKey": pk_set.contains(phys.as_str()),
                        "description": if phys != canon { Value::String(canon) } else { Value::Null },
                    }));
                }
                datasets.push(json!({
                    "urn": format!("urn:li:dataset:(urn:li:dataPlatform:{},{},PROD)", m.source, m.physical_type),
                    "name": m.physical_type,
                    "class": m.class,
                    "schemaMetadata": {
                        "platform": format!("urn:li:dataPlatform:{}", m.source),
                        "schemaName": m.physical_type,
                        "fields": fields,
                    },
                }));
            }
            json!({
                "format": "datahub",
                "formatVersion": version,
                "namespace": def.namespace,
                "version": def.version,
                "datasets": datasets,
            })
        }
        Format::OpenMetadata => {
            let mut tables = Vec::with_capacity(order.len());
            for idx in order {
                let m = &def.mappings[idx];
                mapped_classes.insert(m.class.as_str());
                let cls = def.classes.get(&m.class);
                let rev = m.physical_columns();
                let mut prop_entries = BTreeMap::<String, String>::new();
                if let Some(c) = cls {
                    for p in &c.properties {
                        let phys = rev.get(p).cloned().unwrap_or_else(|| p.clone());
                        prop_entries.insert(phys, p.clone());
                    }
                }
                for (phys, canon) in &m.property_map {
                    prop_entries
                        .entry(phys.clone())
                        .or_insert_with(|| canon.clone());
                }
                for pk in &m.identity {
                    prop_entries.entry(pk.clone()).or_insert_with(|| pk.clone());
                }
                let pk_set: BTreeSet<&str> = m.identity.iter().map(String::as_str).collect();
                let mut columns = Vec::with_capacity(prop_entries.len());
                for (phys, canon) in prop_entries {
                    let pdef = def.property_defs.get(&canon);
                    let vt = pdef.map(|p| p.value_type.as_str()).unwrap_or("Text");
                    let (om_type, approx) = to_openmetadata_type(vt);
                    if approx {
                        report.push(loss_entry(
                            format!("/tables/{}/columns/{phys}", m.physical_type),
                            "property_type",
                            Disposition::Approximated,
                            "OPENMETADATA_TYPE_APPROXIMATED",
                            "AIKOQL type approximated to OpenMetadata column type",
                        ));
                    }
                    let is_pk = pk_set.contains(phys.as_str());
                    let is_uniq = single_unique.contains(&(m.class.as_str(), canon.as_str()))
                        || single_unique.contains(&(m.class.as_str(), phys.as_str()));
                    let not_null = pdef.map(|p| p.required || !p.nullable).unwrap_or(false);
                    let constraint = if is_pk && m.identity.len() == 1 {
                        "PRIMARY_KEY"
                    } else if is_uniq {
                        "UNIQUE"
                    } else if not_null {
                        "NOT_NULL"
                    } else {
                        "NULL"
                    };
                    let mut col = Map::new();
                    col.insert("name".into(), Value::String(phys.clone()));
                    col.insert("dataType".into(), Value::String(om_type.into()));
                    col.insert("dataTypeDisplay".into(), Value::String(vt.into()));
                    col.insert("constraint".into(), Value::String(constraint.into()));
                    if phys != canon {
                        col.insert("displayName".into(), Value::String(canon));
                    }
                    columns.push(Value::Object(col));
                }
                let mut tbl = json!({
                    "name": m.physical_type,
                    "displayName": m.class,
                    "fullyQualifiedName": format!("{}.{}", m.source, m.physical_type),
                    "tableType": "Regular",
                    "columns": columns,
                });
                if m.identity.len() > 1 {
                    tbl["tableConstraints"] = json!([{
                        "constraintType": "PRIMARY_KEY",
                        "columns": m.identity,
                    }]);
                }
                tables.push(tbl);
            }
            json!({
                "format": "openmetadata",
                "formatVersion": version,
                "namespace": def.namespace,
                "version": def.version,
                "tables": tables,
            })
        }
        _ => unreachable!(),
    };

    for cls in def.classes.keys() {
        if !mapped_classes.contains(cls.as_str()) {
            report.push(loss_entry(
                format!("/classes/{cls}"),
                "class",
                Disposition::Dropped,
                "NO_MAPPING",
                "unmapped ontology class has no catalog table/dataset",
            ));
        }
    }
    report_extensions(&def, &mut report);

    if report.overflow() {
        return Err(fail_export(
            Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_OUTPUT_TOO_LARGE",
                "conversion loss report exceeds byte limit",
            ),
            report.into(),
        ));
    }
    let report: LossReport = report.into();
    bounded_json(&document).map_err(|err| fail_export(err, report.clone()))?;
    report
        .check(allow_approximation, allow_drop)
        .map_err(|err| fail_export(err, report.clone()))?;
    Ok(Export { document, report })
}

/// Proposal-only import of DataHub (`Format::DataHub`) or OpenMetadata
/// (`Format::OpenMetadata`) JSON documents.
pub fn import(
    parsed: &Preflight,
    bindings: &BTreeMap<String, String>,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Import, ImportFailure> {
    let format = parsed.format();
    let mut report = BoundedReport::new(LossReport {
        format: format.as_wire().into(),
        format_version: parsed.version().to_owned(),
        source_digest: parsed.digest().to_owned(),
        losses: Vec::new(),
    });
    let root = parsed.document().as_object().ok_or_else(|| {
        fail_import(
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_DOCUMENT_INVALID",
                "catalog document root must be an object",
            ),
            report.clone().into(),
        )
    })?;
    let namespace = root
        .get("namespace")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("imported_catalog")
        .to_owned();
    let version = root
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("1.0.0")
        .to_owned();
    let mut def = OntologyDef {
        namespace,
        version,
        ..OntologyDef::default()
    };

    match format {
        Format::DataHub => {
            let datasets = root
                .get("datasets")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .ok_or_else(|| {
                    fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "DataHub document requires non-empty datasets array",
                        ),
                        report.clone().into(),
                    )
                })?;
            for ds in datasets {
                let name = ds["name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        fail_import(
                            Error::new(
                                ErrorKind::Invalid,
                                "INTERCHANGE_DOCUMENT_INVALID",
                                "DataHub dataset requires non-empty name",
                            ),
                            report.clone().into(),
                        )
                    })?;
                let Some(source) = bindings.get(name).filter(|s| !s.trim().is_empty()) else {
                    return Err(fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_SOURCE_BINDING_MISSING",
                            "explicit source_bindings entry required for every DataHub dataset",
                        ),
                        report.into(),
                    ));
                };
                let class_name = ds["class"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(name)
                    .to_owned();
                let fields = ds["schemaMetadata"]["fields"].as_array().ok_or_else(|| {
                    fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "DataHub dataset requires schemaMetadata.fields array",
                        ),
                        report.clone().into(),
                    )
                })?;
                let mut class_props = Vec::new();
                let mut identity = Vec::new();
                for f in fields {
                    let fpath = f["fieldPath"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            fail_import(
                                Error::new(
                                    ErrorKind::Invalid,
                                    "INTERCHANGE_DOCUMENT_INVALID",
                                    "DataHub field requires fieldPath",
                                ),
                                report.clone().into(),
                            )
                        })?;
                    let raw_type = f["type"].as_str().unwrap_or("string");
                    let Some((vt, approx)) = from_datahub_type(raw_type) else {
                        return Err(fail_import(
                            Error::new(
                                ErrorKind::Invalid,
                                "INTERCHANGE_DOCUMENT_INVALID",
                                "unsupported DataHub field type",
                            ),
                            report.into(),
                        ));
                    };
                    if approx {
                        report.push(loss_entry(
                            format!("/datasets/{name}/fields/{fpath}"),
                            "property_type",
                            Disposition::Approximated,
                            "DATAHUB_TYPE_APPROXIMATED",
                            "DataHub complex type approximated to AIKOQL Json",
                        ));
                    }
                    let nullable = f["nullable"].as_bool().unwrap_or(true);
                    if f["isPartOfKey"].as_bool().unwrap_or(false) {
                        identity.push(fpath.to_owned());
                    }
                    def.property_defs
                        .entry(fpath.to_owned())
                        .or_insert_with(|| PropertyDef {
                            name: fpath.to_owned(),
                            value_type: vt.to_owned(),
                            required: !nullable,
                            nullable,
                            ..PropertyDef::default()
                        });
                    class_props.push(fpath.to_owned());
                }
                def.classes
                    .entry(class_name.clone())
                    .or_insert_with(|| ClassDef {
                        name: class_name.clone(),
                        properties: class_props,
                        ..ClassDef::default()
                    });
                def.mappings.push(MappingEntry {
                    source: source.clone(),
                    physical_type: name.to_owned(),
                    class: class_name,
                    identity,
                    ..MappingEntry::default()
                });
            }
        }
        Format::OpenMetadata => {
            let tables = root
                .get("tables")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .ok_or_else(|| {
                    fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "OpenMetadata document requires non-empty tables array",
                        ),
                        report.clone().into(),
                    )
                })?;
            for (t_idx, tbl) in tables.iter().enumerate() {
                let name = tbl["name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        fail_import(
                            Error::new(
                                ErrorKind::Invalid,
                                "INTERCHANGE_DOCUMENT_INVALID",
                                "OpenMetadata table requires non-empty name",
                            ),
                            report.clone().into(),
                        )
                    })?;
                let Some(source) = bindings.get(name).filter(|s| !s.trim().is_empty()) else {
                    return Err(fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_SOURCE_BINDING_MISSING",
                            "explicit source_bindings entry required for every OpenMetadata table",
                        ),
                        report.into(),
                    ));
                };
                let class_name = tbl["displayName"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(name)
                    .to_owned();
                let cols = tbl["columns"].as_array().ok_or_else(|| {
                    fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_DOCUMENT_INVALID",
                            "OpenMetadata table requires columns array",
                        ),
                        report.clone().into(),
                    )
                })?;
                let mut class_props = Vec::new();
                let mut identity = Vec::new();
                for (c_idx, col) in cols.iter().enumerate() {
                    let cname = col["name"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            fail_import(
                                Error::new(
                                    ErrorKind::Invalid,
                                    "INTERCHANGE_DOCUMENT_INVALID",
                                    "OpenMetadata column requires name",
                                ),
                                report.clone().into(),
                            )
                        })?;
                    let raw_type = col["dataType"].as_str().unwrap_or("STRING");
                    let Some((vt, _)) = from_openmetadata_type(raw_type) else {
                        return Err(fail_import(
                            Error::new(
                                ErrorKind::Invalid,
                                "INTERCHANGE_DOCUMENT_INVALID",
                                "unsupported OpenMetadata column dataType",
                            ),
                            report.into(),
                        ));
                    };
                    let constraint = col["constraint"].as_str().unwrap_or("NULL");
                    let required = matches!(constraint, "PRIMARY_KEY" | "NOT_NULL");
                    if constraint == "PRIMARY_KEY" {
                        identity.push(cname.to_owned());
                    } else if constraint == "UNIQUE" {
                        def.constraints.push(ConstraintDef {
                            id: format!("om_unique_{t_idx}_{c_idx}"),
                            check: ConstraintCheck::Unique {
                                class: class_name.clone(),
                                properties: vec![cname.to_owned()],
                            },
                            severity: ConstraintSeverity::Error,
                            status: DefinitionStatus::Draft,
                        });
                    }
                    def.property_defs
                        .entry(cname.to_owned())
                        .or_insert_with(|| PropertyDef {
                            name: cname.to_owned(),
                            value_type: vt.to_owned(),
                            required,
                            nullable: !required,
                            ..PropertyDef::default()
                        });
                    class_props.push(cname.to_owned());
                }
                if let Some(tcs) = tbl["tableConstraints"].as_array() {
                    for tc in tcs {
                        if tc["constraintType"].as_str() == Some("PRIMARY_KEY") {
                            if let Some(pk_cols) = tc["columns"].as_array() {
                                identity = pk_cols
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect();
                            }
                        }
                    }
                }
                def.classes
                    .entry(class_name.clone())
                    .or_insert_with(|| ClassDef {
                        name: class_name.clone(),
                        properties: class_props,
                        ..ClassDef::default()
                    });
                def.mappings.push(MappingEntry {
                    source: source.clone(),
                    physical_type: name.to_owned(),
                    class: class_name,
                    identity,
                    ..MappingEntry::default()
                });
            }
        }
        _ => unreachable!(),
    }

    if def.validate().is_err() {
        return Err(fail_import(
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_ONTOLOGY_INVALID",
                "imported catalog ontology failed validation",
            ),
            report.into(),
        ));
    }
    super::check_import_mapping_keys(&def)
        .map_err(|err| fail_import(err, report.clone().into()))?;
    let report: LossReport = report.into();
    let props = def.to_property_map();
    bounded_json(&LosslessPropertyMap(&props)).map_err(|err| fail_import(err, report.clone()))?;
    report
        .check(allow_approximation, allow_drop)
        .map_err(|err| fail_import(err, report.clone()))?;
    Ok(Import {
        definition: def,
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interchange::preflight_import;

    fn sample() -> PropertyMap {
        let mut def = OntologyDef {
            namespace: "nyc.catalog".into(),
            version: "1.0.0".into(),
            ..OntologyDef::default()
        };
        def.classes.insert(
            "Lot".into(),
            ClassDef {
                name: "Lot".into(),
                properties: vec!["tenant_id".into(), "lot_id".into(), "area".into()],
                ..ClassDef::default()
            },
        );
        for (n, t, req) in [
            ("tenant_id", "Text", true),
            ("lot_id", "Int", true),
            ("area", "Float", false),
        ] {
            def.property_defs.insert(
                n.into(),
                PropertyDef {
                    name: n.into(),
                    value_type: t.into(),
                    required: req,
                    nullable: !req,
                    ..PropertyDef::default()
                },
            );
        }
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "tax_lots".into(),
            class: "Lot".into(),
            identity: vec!["tenant_id".into(), "lot_id".into()],
            ..MappingEntry::default()
        });
        def.to_property_map()
    }

    #[test]
    fn datahub_export_and_import_round_trip() {
        let exp = export(&sample(), Format::DataHub, false, false).unwrap();
        assert_eq!(exp.document["datasets"][0]["name"], "tax_lots");
        let pre = preflight_import(Format::DataHub, &exp.document.to_string()).unwrap();
        let bindings = BTreeMap::from([("tax_lots".into(), "pg".into())]);
        let imp = import(&pre, &bindings, false, false).unwrap();
        assert_eq!(imp.definition.mappings[0].identity.len(), 2);
    }

    #[test]
    fn openmetadata_export_and_import_round_trip() {
        let exp = export(&sample(), Format::OpenMetadata, false, false).unwrap();
        assert_eq!(exp.document["tables"][0]["name"], "tax_lots");
        assert!(exp.document["tables"][0]["tableConstraints"].is_array());
        let pre = preflight_import(Format::OpenMetadata, &exp.document.to_string()).unwrap();
        let bindings = BTreeMap::from([("tax_lots".into(), "pg".into())]);
        let imp = import(&pre, &bindings, false, false).unwrap();
        assert_eq!(
            imp.definition.mappings[0].identity,
            vec!["tenant_id", "lot_id"]
        );
    }
}
