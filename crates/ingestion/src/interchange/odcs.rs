//! Open Data Contract Standard (ODCS) adapter.
//!
//! Exports stored ontologies as ODCS `v3.1.0` or `v3.0.0` DataContract documents
//! (JSON or YAML) and imports ODCS `v3.1.x`, `v3.0.x`, and backward-compatible
//! `v2.2.x` documents strictly as untrusted proposals.
//!
//! Root objects conform to ODCS `additionalProperties: false` — AIKOQL metadata
//! is placed inside `customProperties`, never as unknown root keys.

use super::{
    bounded_json, bounded_source_digest, check_stored_ontology_budget, BoundedReport, Disposition,
    Error, ErrorKind, Format, LossEntry, LossReport, LosslessPropertyMap, Preflight,
    MAX_OUTPUT_BYTES,
};
use aikoql_kernel::knowledge::definitions::{
    ConstraintCheck, ConstraintDef, ConstraintSeverity, DefinitionStatus, SemanticRef,
};
use aikoql_kernel::knowledge::kom::PropertyMap;
use aikoql_kernel::knowledge::ontology::{
    ClassDef, LinkDef, MappingEntry, OntologyDef, PropertyDef, RelDef,
};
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OdcsVersion {
    V3_1,
    V3_0,
    V2_2,
}

const KNOWN_ROOT_KEYS: &[&str] = &[
    "apiVersion",
    "kind",
    "id",
    "name",
    "version",
    "status",
    "domain",
    "dataProduct",
    "tenant",
    "description",
    "schema",
    "team",
    "roles",
    "slaProperties",
    "slaDefaultElement",
    "support",
    "price",
    "servers",
    "tags",
    "customProperties",
    "contractCreatedTs",
    "authoritativeDefinitions",
];

const V22_EXTRA_ROOT_KEYS: &[&str] = &["info", "dataset"];

const HANDLED_ROOT_KEYS: &[&str] = &[
    "apiVersion",
    "kind",
    "id",
    "name",
    "version",
    "status",
    "schema",
    "slaProperties",
    "customProperties",
];

const KNOWN_ROOT_CUSTOM_KEYS: &[&str] = &["aikoql.namespace", "aikoql.schema_version"];

const KNOWN_SCHEMA_CUSTOM_KEYS: &[&str] = &[
    "aikoql.source",
    "aikoql.storage",
    "aikoql.watermark",
    "aikoql.allow_duplicates",
    "aikoql.authority",
    "aikoql.domain",
    "aikoql.classification",
    "aikoql.sensitivity",
];

/// Parse and validate an ODCS `apiVersion` string.
/// Accepts `v3.1.x`/`3.1.x`, `v3.0.x`/`3.0.x`, and backward-compat `v2.2.x`/`2.2.x`.
/// Rejects older versions (`v2.1.x`, `v1.x`, etc.) and unknown future versions.
pub(crate) fn parse_odcs_version(raw: &str) -> Option<(OdcsVersion, bool)> {
    let (stripped, had_v_prefix) = match raw.strip_prefix('v') {
        Some(rest) => (rest, true),
        None => (raw, false),
    };
    let mut parts = stripped.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch_str = parts.next()?;
    if parts.next().is_some()
        || patch_str.is_empty()
        || !patch_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let _patch = patch_str.parse::<u32>().ok()?;
    let ver = match (major, minor) {
        (3, 1) => OdcsVersion::V3_1,
        (3, 0) => OdcsVersion::V3_0,
        (2, 2) => OdcsVersion::V2_2,
        _ => return None,
    };
    Some((ver, had_v_prefix))
}

/// Deterministic YAML serialization of the same ODCS model used by JSON export.
pub fn export_yaml(
    properties: &PropertyMap,
    format: Format,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Export, ExportFailure> {
    let mut exported = export(properties, format, allow_approximation, allow_drop)?;
    let yaml = serde_saphyr::to_string(&exported.document).map_err(|_| ExportFailure {
        error: Error::new(
            ErrorKind::Invalid,
            "INTERCHANGE_OUTPUT_INVALID",
            "ODCS YAML serialization failed",
        ),
        report: Box::new(exported.report.clone()),
    })?;
    if yaml.len() > MAX_OUTPUT_BYTES {
        return Err(ExportFailure {
            error: Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_OUTPUT_TOO_LARGE",
                "ODCS YAML exceeds output limit",
            ),
            report: Box::new(exported.report),
        });
    }
    exported.document = Value::String(yaml);
    Ok(exported)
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

fn invalid_field(message: &'static str) -> Error {
    Error::new(ErrorKind::Invalid, "INTERCHANGE_ODCS_INVALID", message)
}

fn opt_bool(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, Error> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid_field("boolean field has wrong JSON type")),
    }
}

fn opt_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Error> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid_field("string field has wrong JSON type")),
    }
}

fn opt_array<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<Option<&'a [Value]>, Error> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Array(a)) => Ok(Some(a.as_slice())),
        Some(_) => Err(invalid_field("array field has wrong JSON type")),
    }
}

fn opt_object<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, Error> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(invalid_field("object field has wrong JSON type")),
    }
}

fn opt_non_empty_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Error> {
    match opt_str(obj, key)? {
        None => Ok(None),
        Some(s) if !s.trim().is_empty() => Ok(Some(s)),
        Some(_) => Err(invalid_field("string field must not be blank")),
    }
}

fn value_type_to_logical(value_type: &str) -> (&'static str, bool) {
    match value_type {
        "Text" => ("string", false),
        "Int" => ("integer", false),
        "Float" => ("number", false),
        "Bool" => ("boolean", false),
        "Date" => ("date", false),
        "DateTime" => ("timestamp", false),
        "Json" => ("object", true),
        _ => ("string", true),
    }
}

fn logical_to_value_type(logical: &str) -> Option<(&'static str, bool)> {
    match logical {
        "string" => Some(("Text", false)),
        "integer" => Some(("Int", false)),
        "number" => Some(("Float", false)),
        "boolean" => Some(("Bool", false)),
        "date" => Some(("Date", false)),
        "timestamp" => Some(("DateTime", false)),
        "object" => Some(("Json", true)),
        "array" => Some(("Json", true)),
        _ => None,
    }
}

fn is_valid_storage(s: &str) -> bool {
    matches!(s, "materialized" | "federated" | "cached")
}

fn push_custom_prop(out: &mut Vec<Value>, property: &str, value: Value) {
    out.push(json!({ "property": property, "value": value }));
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "ontology".into()
    } else {
        out
    }
}

/// Export a stored ontology property map as an ODCS `v3.1.0` or `v3.0.0` DataContract.
pub fn export(
    properties: &PropertyMap,
    format: Format,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Export, ExportFailure> {
    let (api_version, is_v31) = match format {
        Format::Odcs31 => ("v3.1.0", true),
        Format::Odcs30 => ("v3.0.0", false),
        _ => {
            return Err(fail_export(
                Error::new(
                    ErrorKind::UnsupportedFormat,
                    "INTERCHANGE_FORMAT_UNSUPPORTED",
                    "ODCS export requires odcs_3_1 or odcs_3_0 format",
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
                format_version: api_version.into(),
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
                format_version: api_version.into(),
                source_digest: source_digest.clone(),
                losses: Vec::new(),
            },
        )
    })?;

    let mut report = BoundedReport::new(LossReport {
        format: format.as_wire().into(),
        format_version: api_version.into(),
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

    // Compute deterministic schema name per mapping index.
    let mut class_counts = BTreeMap::<&str, usize>::new();
    for m in &def.mappings {
        *class_counts.entry(m.class.as_str()).or_default() += 1;
    }
    let mut mapping_order: Vec<usize> = (0..def.mappings.len()).collect();
    mapping_order.sort_by(|&a, &b| {
        let ma = &def.mappings[a];
        let mb = &def.mappings[b];
        (&ma.source, &ma.physical_type, &ma.class).cmp(&(&mb.source, &mb.physical_type, &mb.class))
    });

    let mut schema_names = BTreeMap::<usize, String>::new();
    let mut used_schema_names = BTreeSet::<String>::new();
    let mut target_lookup = BTreeMap::<(&str, &str), String>::new();
    for &idx in &mapping_order {
        let m = &def.mappings[idx];
        let base = if class_counts.get(m.class.as_str()).copied().unwrap_or(0) > 1 {
            format!("{}_{}", m.source, m.physical_type)
        } else if !m.physical_type.is_empty() {
            m.physical_type.clone()
        } else {
            m.class.clone()
        };
        let mut name = base.clone();
        let mut suffix = 2usize;
        while !used_schema_names.insert(name.clone()) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        target_lookup.insert((m.source.as_str(), m.physical_type.as_str()), name.clone());
        schema_names.insert(idx, name);
    }

    // Index single-column Unique, AllowedValues, Required, and Range constraints per class.
    let mut single_unique = BTreeSet::<(&str, &str)>::new();
    let mut allowed_values = BTreeMap::<(&str, &str), Vec<String>>::new();
    let mut ranges = BTreeMap::<(&str, &str), (Option<String>, Option<String>)>::new();
    let mut required_constraints = BTreeSet::<(&str, &str)>::new();
    let mut applied_required = BTreeSet::<(String, String)>::new();
    for (c_idx, c) in def.constraints.iter().enumerate() {
        match &c.check {
            ConstraintCheck::Unique { class, properties } if properties.len() == 1 => {
                single_unique.insert((class.as_str(), properties[0].as_str()));
            }
            ConstraintCheck::AllowedValues { property, values } => match property {
                SemanticRef::Property { class, property } => {
                    let key = (class.as_str(), property.as_str());
                    match allowed_values.entry(key) {
                        std::collections::btree_map::Entry::Occupied(_) => {
                            report.push(loss_entry(
                                format!("/constraints/{c_idx}"),
                                "constraint",
                                Disposition::Dropped,
                                "AIKOQL_EXTENSION",
                                "duplicate AllowedValues constraint for same property dropped",
                            ));
                        }
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(values.clone());
                        }
                    }
                }
                _ => {
                    report.push(loss_entry(
                        format!("/constraints/{c_idx}"),
                        "constraint",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "non-property AllowedValues constraint has no ODCS mapping",
                    ));
                }
            },
            ConstraintCheck::Range { property, min, max } => match property {
                SemanticRef::Property { class, property } => {
                    let key = (class.as_str(), property.as_str());
                    match ranges.entry(key) {
                        std::collections::btree_map::Entry::Occupied(_) => {
                            report.push(loss_entry(
                                format!("/constraints/{c_idx}"),
                                "constraint",
                                Disposition::Dropped,
                                "AIKOQL_EXTENSION",
                                "duplicate Range constraint for same property dropped",
                            ));
                        }
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert((min.clone(), max.clone()));
                        }
                    }
                }
                _ => {
                    report.push(loss_entry(
                        format!("/constraints/{c_idx}"),
                        "constraint",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "non-property Range constraint has no ODCS mapping",
                    ));
                }
            },
            ConstraintCheck::Required { property } => match property {
                SemanticRef::Property { class, property } => {
                    required_constraints.insert((class.as_str(), property.as_str()));
                    report.push(loss_entry(
                        format!("/constraints/{c_idx}"),
                        "constraint",
                        Disposition::Approximated,
                        "ODCS_CONSTRAINT_APPROXIMATED",
                        "Required constraint merged into properties[].required; id/severity/status dropped",
                    ));
                }
                _ => {
                    report.push(loss_entry(
                        format!("/constraints/{c_idx}"),
                        "constraint",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "non-property Required constraint has no ODCS mapping",
                    ));
                }
            },
            _ => {
                report.push(loss_entry(
                    format!("/constraints/{c_idx}"),
                    "constraint",
                    Disposition::Dropped,
                    "AIKOQL_EXTENSION",
                    "constraint kind has no ODCS equivalent",
                ));
            }
        }
    }

    let mut mapped_classes = BTreeSet::<&str>::new();
    let mut schemas = Vec::with_capacity(mapping_order.len());
    let mut sla_properties = Vec::new();
    let mut represented_rels = BTreeSet::<(String, Option<String>)>::new();

    for &idx in &mapping_order {
        let m = &def.mappings[idx];
        mapped_classes.insert(m.class.as_str());
        let schema_name = schema_names[&idx].clone();
        let class_def = def.classes.get(&m.class);

        let canonical_to_physical = m.physical_columns();

        let mut prop_entries = BTreeMap::<String, String>::new(); // physical -> canonical
        if let Some(cls) = class_def {
            for canonical in &cls.properties {
                let physical = canonical_to_physical
                    .get(canonical)
                    .cloned()
                    .unwrap_or_else(|| canonical.clone());
                prop_entries.insert(physical, canonical.clone());
            }
        }
        for (physical, canonical) in &m.property_map {
            prop_entries
                .entry(physical.clone())
                .or_insert_with(|| canonical.clone());
        }
        for col in &m.identity {
            prop_entries
                .entry(col.clone())
                .or_insert_with(|| col.clone());
        }
        for link in &m.links {
            prop_entries
                .entry(link.column.clone())
                .or_insert_with(|| link.column.clone());
        }

        let pk_positions: BTreeMap<&str, usize> = m
            .identity
            .iter()
            .enumerate()
            .map(|(i, col)| (col.as_str(), i + 1))
            .collect();

        let mut links_by_col = BTreeMap::<&str, Vec<(usize, &LinkDef)>>::new();
        for (l_idx, link) in m.links.iter().enumerate() {
            links_by_col
                .entry(link.column.as_str())
                .or_default()
                .push((l_idx, link));
            if link.dangling_policy.is_some() {
                report.push(loss_entry(
                    format!("/mappings/{idx}/links/{l_idx}/dangling_policy"),
                    "dangling_policy",
                    Disposition::Dropped,
                    "AIKOQL_EXTENSION",
                    "dangling_policy has no ODCS equivalent",
                ));
            }
            if !link.extra.is_empty() {
                report.push(loss_entry(
                    format!("/mappings/{idx}/links/{l_idx}/extra"),
                    "extra",
                    Disposition::Dropped,
                    "AIKOQL_EXTENSION",
                    "unknown link extension fields have no ODCS equivalent",
                ));
            }
        }

        let mut props_json = Vec::with_capacity(prop_entries.len());
        for (physical_col, canonical_name) in &prop_entries {
            let pdef = def.property_defs.get(canonical_name);
            let value_type = match pdef {
                Some(p) => p.value_type.as_str(),
                None => {
                    report.push(loss_entry(
                        format!("/schema/{schema_name}/properties/{physical_col}"),
                        "property_type",
                        Disposition::Approximated,
                        "ODCS_PROPERTY_TYPE_DEFAULTED",
                        "column has no PropertyDef; defaulted logicalType to string",
                    ));
                    "Text"
                }
            };
            let (logical_type, approx_type) = value_type_to_logical(value_type);
            if approx_type {
                report.push(loss_entry(
                    format!("/schema/{schema_name}/properties/{physical_col}/logicalType"),
                    "property_type",
                    Disposition::Approximated,
                    "ODCS_TYPE_APPROXIMATED",
                    "AIKOQL value type approximated to ODCS logicalType",
                ));
            }

            let mut prop_obj = Map::new();
            prop_obj.insert("name".into(), Value::String(physical_col.clone()));
            if physical_col != canonical_name {
                prop_obj.insert("businessName".into(), Value::String(canonical_name.clone()));
            }
            prop_obj.insert("logicalType".into(), Value::String(logical_type.into()));

            let physical_type = match pdef.and_then(|p| p.decimal) {
                Some((prec, scale)) => {
                    report.push(loss_entry(
                        format!("/property_defs/{canonical_name}/decimal"),
                        "decimal",
                        Disposition::Approximated,
                        "ODCS_DECIMAL_APPROXIMATED",
                        "exact decimal(precision,scale) exported only in informational physicalType",
                    ));
                    format!("decimal({prec},{scale})")
                }
                None => value_type.to_owned(),
            };
            prop_obj.insert("physicalType".into(), Value::String(physical_type));

            let req_by_constraint = required_constraints
                .contains(&(m.class.as_str(), canonical_name.as_str()))
                || required_constraints.contains(&(m.class.as_str(), physical_col.as_str()));
            if required_constraints.contains(&(m.class.as_str(), canonical_name.as_str())) {
                applied_required.insert((m.class.clone(), canonical_name.clone()));
            }
            if required_constraints.contains(&(m.class.as_str(), physical_col.as_str())) {
                applied_required.insert((m.class.clone(), physical_col.clone()));
            }

            if let Some(p) = pdef {
                let req = p.required || !p.nullable || req_by_constraint;
                prop_obj.insert("required".into(), Value::Bool(req));
                if p.required != !p.nullable {
                    report.push(loss_entry(
                        format!("/property_defs/{canonical_name}"),
                        "nullability",
                        Disposition::Approximated,
                        "ODCS_REQUIRED_NULLABLE_MERGED",
                        "ODCS represents required and non-nullable with a single required boolean",
                    ));
                }
                if let Some(cls) = &p.classification {
                    prop_obj.insert("classification".into(), Value::String(cls.clone()));
                }
                if p.unit.is_some() {
                    report.push(loss_entry(
                        format!("/property_defs/{canonical_name}/unit"),
                        "unit",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "property unit has no standard ODCS field",
                    ));
                }
                if p.currency.is_some() || p.currency_property.is_some() {
                    report.push(loss_entry(
                        format!("/property_defs/{canonical_name}/currency"),
                        "currency",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "property currency has no standard ODCS field",
                    ));
                }
                if p.sensitivity.is_some() {
                    report.push(loss_entry(
                        format!("/property_defs/{canonical_name}/sensitivity"),
                        "sensitivity",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "property sensitivity has no standard ODCS field",
                    ));
                }
                if !p.extra.is_empty() {
                    report.push(loss_entry(
                        format!("/property_defs/{canonical_name}/extra"),
                        "extra",
                        Disposition::Dropped,
                        "AIKOQL_EXTENSION",
                        "unknown property extension fields have no ODCS equivalent",
                    ));
                }
            } else if req_by_constraint {
                prop_obj.insert("required".into(), Value::Bool(true));
            }

            if single_unique.contains(&(m.class.as_str(), canonical_name.as_str()))
                || single_unique.contains(&(m.class.as_str(), physical_col.as_str()))
            {
                prop_obj.insert("unique".into(), Value::Bool(true));
            }

            if let Some(&pos) = pk_positions.get(physical_col.as_str()) {
                prop_obj.insert("primaryKey".into(), Value::Bool(true));
                prop_obj.insert(
                    "primaryKeyPosition".into(),
                    Value::Number((pos as u64).into()),
                );
            }

            let mut quality = Vec::new();
            if let Some(vals) = allowed_values
                .get(&(m.class.as_str(), canonical_name.as_str()))
                .or_else(|| allowed_values.get(&(m.class.as_str(), physical_col.as_str())))
            {
                quality.push(json!({
                    "type": "library",
                    "metric": "invalidValues",
                    "mustBe": 0,
                    "arguments": {
                        "validValues": vals,
                    }
                }));
            }
            if let Some((min, max)) = ranges
                .get(&(m.class.as_str(), canonical_name.as_str()))
                .or_else(|| ranges.get(&(m.class.as_str(), physical_col.as_str())))
            {
                let mut opts = Map::new();
                if let Some(lo) = min {
                    match lo.parse::<f64>().ok().filter(|n| n.is_finite()).and_then(serde_json::Number::from_f64) {
                        Some(num) => {
                            opts.insert("minimum".into(), Value::Number(num));
                        }
                        None => report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{physical_col}/logicalTypeOptions/minimum"),
                            "range_bound",
                            Disposition::Dropped,
                            "AIKOQL_EXTENSION",
                            "non-finite or non-numeric Range minimum cannot be exported to ODCS",
                        )),
                    }
                }
                if let Some(hi) = max {
                    match hi.parse::<f64>().ok().filter(|n| n.is_finite()).and_then(serde_json::Number::from_f64) {
                        Some(num) => {
                            opts.insert("maximum".into(), Value::Number(num));
                        }
                        None => report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{physical_col}/logicalTypeOptions/maximum"),
                            "range_bound",
                            Disposition::Dropped,
                            "AIKOQL_EXTENSION",
                            "non-finite or non-numeric Range maximum cannot be exported to ODCS",
                        )),
                    }
                }
                if !opts.is_empty() {
                    prop_obj.insert("logicalTypeOptions".into(), Value::Object(opts));
                }
            }
            if !quality.is_empty() {
                prop_obj.insert("quality".into(), Value::Array(quality));
            }

            if let Some(links) = links_by_col.get(physical_col.as_str()) {
                if is_v31 {
                    let mut rels_json = Vec::new();
                    for (_, link) in links {
                        if let Some(target_schema) = target_lookup
                            .get(&(link.target_source.as_str(), link.target_type.as_str()))
                        {
                            if target_schema.contains('.') || link.target_column.contains('.') {
                                report.push(loss_entry(
                                    format!("/mappings/{idx}/links/{}", link.name),
                                    "link",
                                    Disposition::Dropped,
                                    "ODCS_LINK_TARGET_UNREPRESENTABLE",
                                    "schema or column name containing '.' cannot be unambiguously encoded in ODCS relationships[].to",
                                ));
                                continue;
                            }
                            rels_json.push(json!({
                                "type": "foreignKey",
                                "to": format!("{target_schema}.{}", link.target_column),
                            }));
                            represented_rels.insert((link.name.clone(), Some(m.class.clone())));
                            report.push(loss_entry(
                                format!("/mappings/{idx}/links/{}", link.name),
                                "link_name",
                                Disposition::Approximated,
                                "ODCS_LINK_NAME_APPROXIMATED",
                                "ODCS relationships[] does not carry AIKOQL link name",
                            ));
                        } else {
                            report.push(loss_entry(
                                format!("/mappings/{idx}/links/{}", link.name),
                                "link",
                                Disposition::Dropped,
                                "ODCS_LINK_TARGET_UNMAPPED",
                                "link target container is not present in exported contract",
                            ));
                        }
                    }
                    if !rels_json.is_empty() {
                        prop_obj.insert("relationships".into(), Value::Array(rels_json));
                    }
                } else {
                    for (l_idx, _link) in links {
                        report.push(loss_entry(
                            format!("/mappings/{idx}/links/{l_idx}"),
                            "link",
                            Disposition::Dropped,
                            "ODCS_3_0_RELATIONSHIPS_UNSUPPORTED",
                            "ODCS v3.0.0 does not define properties[].relationships; use odcs_3_1",
                        ));
                    }
                }
            }

            props_json.push(Value::Object(prop_obj));
        }

        let mut schema_obj = Map::new();
        schema_obj.insert("name".into(), Value::String(schema_name.clone()));
        schema_obj.insert("businessName".into(), Value::String(m.class.clone()));
        schema_obj.insert(
            "physicalName".into(),
            Value::String(m.physical_type.clone()),
        );
        schema_obj.insert("logicalType".into(), Value::String("object".into()));
        schema_obj.insert("physicalType".into(), Value::String("table".into()));
        if let Some(desc) = class_def.and_then(|c| c.description.as_ref()) {
            schema_obj.insert("description".into(), Value::String(desc.clone()));
        }
        schema_obj.insert("properties".into(), Value::Array(props_json));

        let mut schema_custom = Vec::new();
        push_custom_prop(
            &mut schema_custom,
            "aikoql.source",
            Value::String(m.source.clone()),
        );
        let storage = m.storage();
        if storage != "materialized" {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.storage",
                Value::String(storage.into()),
            );
        }
        if let Some(wm) = &m.watermark {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.watermark",
                Value::String(wm.clone()),
            );
        }
        if m.allow_duplicates {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.allow_duplicates",
                Value::Bool(true),
            );
        }
        if let Some(auth) = &m.authority {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.authority",
                Value::String(auth.clone()),
            );
        }

        let class_dom = class_def.and_then(|c| c.domain.as_ref());
        if m.domain.is_some() && class_dom.is_some() && m.domain.as_ref() != class_dom {
            report.push(loss_entry(
                format!("/mappings/{idx}/domain"),
                "governance_override",
                Disposition::Approximated,
                "ODCS_GOVERNANCE_OVERRIDE_MERGED",
                "mapping domain overrides differing class domain in ODCS export",
            ));
        }
        if let Some(dom) = m.domain.as_ref().or(class_dom) {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.domain",
                Value::String(dom.clone()),
            );
        }

        let class_cls = class_def.and_then(|c| c.classification.as_ref());
        if m.classification.is_some()
            && class_cls.is_some()
            && m.classification.as_ref() != class_cls
        {
            report.push(loss_entry(
                format!("/mappings/{idx}/classification"),
                "governance_override",
                Disposition::Approximated,
                "ODCS_GOVERNANCE_OVERRIDE_MERGED",
                "mapping classification overrides differing class classification in ODCS export",
            ));
        }
        if let Some(cls) = m.classification.as_ref().or(class_cls) {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.classification",
                Value::String(cls.clone()),
            );
        }

        let class_sens = class_def.and_then(|c| c.sensitivity.as_ref());
        if m.sensitivity.is_some() && class_sens.is_some() && m.sensitivity.as_ref() != class_sens {
            report.push(loss_entry(
                format!("/mappings/{idx}/sensitivity"),
                "governance_override",
                Disposition::Approximated,
                "ODCS_GOVERNANCE_OVERRIDE_MERGED",
                "mapping sensitivity overrides differing class sensitivity in ODCS export",
            ));
        }
        if let Some(sens) = m.sensitivity.as_ref().or(class_sens) {
            push_custom_prop(
                &mut schema_custom,
                "aikoql.sensitivity",
                Value::String(sens.clone()),
            );
        }

        if !schema_custom.is_empty() {
            schema_obj.insert("customProperties".into(), Value::Array(schema_custom));
        }

        if let Some(ttl) = m.cached_ttl_secs() {
            sla_properties.push(json!({
                "property": "freshness",
                "value": ttl,
                "unit": "s",
                "element": schema_name,
            }));
        } else if m.ttl_secs.filter(|&t| t > 0).is_some() {
            report.push(loss_entry(
                format!("/mappings/{idx}/ttl_secs"),
                "ttl_secs",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "ttl_secs on non-cached mapping is not exported as freshness SLA",
            ));
        }

        if !m.asserts.is_empty() {
            report.push(loss_entry(
                format!("/mappings/{idx}/asserts"),
                "asserts",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "entity reconciliation asserts have no ODCS equivalent",
            ));
        }
        if !m.extra.is_empty() {
            report.push(loss_entry(
                format!("/mappings/{idx}/extra"),
                "extra",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "unknown mapping extension fields have no ODCS equivalent",
            ));
        }
        if let Some(cls) = class_def {
            if cls.parent.is_some() {
                report.push(loss_entry(
                    format!("/classes/{}/parent", cls.name),
                    "class_parent",
                    Disposition::Dropped,
                    "AIKOQL_EXTENSION",
                    "single-inheritance class parent has no ODCS equivalent",
                ));
            }
            if !cls.extra.is_empty() {
                report.push(loss_entry(
                    format!("/classes/{}/extra", cls.name),
                    "extra",
                    Disposition::Dropped,
                    "AIKOQL_EXTENSION",
                    "unknown class extension fields have no ODCS equivalent",
                ));
            }
        }

        schemas.push(Value::Object(schema_obj));
    }

    // Report any Required constraints that did not match an exported property.
    for (cls, prop) in required_constraints {
        if !applied_required.contains(&(cls.to_owned(), prop.to_owned())) {
            report.push(loss_entry(
                format!("/constraints/required/{cls}/{prop}"),
                "constraint",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "Required constraint targets an unmapped class or property",
            ));
        }
    }

    // Report unmapped classes honestly.
    for cls_name in def.classes.keys() {
        if !mapped_classes.contains(cls_name.as_str()) {
            report.push(loss_entry(
                format!("/classes/{cls_name}"),
                "class",
                Disposition::Dropped,
                "NO_MAPPING",
                "unmapped ontology class has no ODCS schema table",
            ));
        }
    }

    // Report relationships not represented by an exported foreignKey link (keyed by name + domain).
    for (rel_key, rel) in &def.relationships {
        if !represented_rels.contains(rel_key) {
            report.push(loss_entry(
                format!("/relationships/{}", rel.name),
                "relationship",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "relationship without a matching link has no ODCS equivalent",
            ));
        } else if rel.dangling_policy.is_some() {
            report.push(loss_entry(
                format!("/relationships/{}/dangling_policy", rel.name),
                "dangling_policy",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "dangling_policy has no ODCS equivalent",
            ));
        }
        if !rel.extra.is_empty() {
            report.push(loss_entry(
                format!("/relationships/{}/extra", rel.name),
                "extra",
                Disposition::Dropped,
                "AIKOQL_EXTENSION",
                "unknown relationship extension fields have no ODCS equivalent",
            ));
        }
    }

    for (section, count) in [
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
                "AIKOQL semantic extension has no standard ODCS representation",
            ));
        }
    }
    if !def.extra.is_empty() {
        report.push(loss_entry(
            "/extra".into(),
            "extra",
            Disposition::Dropped,
            "AIKOQL_EXTENSION",
            "unknown ontology extension fields have no ODCS equivalent",
        ));
    }

    let ns = if def.namespace.is_empty() {
        "ontology".to_owned()
    } else {
        def.namespace.clone()
    };
    let ver = if def.version.is_empty() {
        "0.1.0".to_owned()
    } else {
        def.version.clone()
    };

    let mut root = Map::new();
    root.insert("apiVersion".into(), Value::String(api_version.into()));
    root.insert("kind".into(), Value::String("DataContract".into()));
    root.insert("id".into(), Value::String(sanitize_slug(&ns)));
    root.insert("name".into(), Value::String(ns.clone()));
    root.insert("version".into(), Value::String(ver));
    root.insert("status".into(), Value::String("active".into()));
    root.insert("schema".into(), Value::Array(schemas));
    if !sla_properties.is_empty() {
        root.insert("slaProperties".into(), Value::Array(sla_properties));
    }
    let mut root_custom = Vec::new();
    push_custom_prop(&mut root_custom, "aikoql.namespace", Value::String(ns));
    if let Some(sv) = def.schema_version {
        push_custom_prop(
            &mut root_custom,
            "aikoql.schema_version",
            Value::Number((sv as u64).into()),
        );
    }
    if !root_custom.is_empty() {
        root.insert("customProperties".into(), Value::Array(root_custom));
    }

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
    let document = Value::Object(root);
    let report: LossReport = report.into();
    bounded_json(&document).map_err(|err| fail_export(err, report.clone()))?;
    report
        .check(allow_approximation, allow_drop)
        .map_err(|err| fail_export(err, report.clone()))?;

    Ok(Export { document, report })
}

fn parse_custom_properties(
    arr: &[Value],
    path: &str,
    known_aikoql_keys: &[&str],
    report: &mut BoundedReport,
) -> Result<BTreeMap<String, Value>, Error> {
    let mut out = BTreeMap::new();
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| invalid_field("customProperties entry must be an object"))?;
        let prop_key = opt_non_empty_str(obj, "property")?;
        let alias_key = opt_non_empty_str(obj, "key")?;
        let key = match (prop_key, alias_key) {
            (Some(k), _) => k,
            (None, Some(k)) => {
                report.push(loss_entry(
                    format!("{path}/customProperties/{idx}/key"),
                    "custom_property_key",
                    Disposition::Approximated,
                    "ODCS_CUSTOM_PROPERTY_KEY_ALIAS",
                    "non-standard customProperties.key accepted as property",
                ));
                k
            }
            (None, None) => {
                return Err(invalid_field(
                    "customProperties entry requires property or key string",
                ));
            }
        };
        let val = obj.get("value").cloned().unwrap_or(Value::Null);
        if out.contains_key(key) {
            return Err(invalid_field("duplicate key in customProperties"));
        }
        if !known_aikoql_keys.contains(&key) {
            report.push(loss_entry(
                format!("{path}/customProperties/{idx}"),
                "custom_property",
                Disposition::Dropped,
                "ODCS_CUSTOM_PROPERTY_IGNORED",
                "customProperties entry has no typed AIKOQL ontology field",
            ));
        }
        out.insert(key.to_owned(), val);
    }
    Ok(out)
}

/// Import an ODCS `v3.1.x`, `v3.0.x`, or backward-compatible `v2.2.x` document
/// as an untrusted `OntologyDef` proposal bundle.
pub fn import(
    parsed: &Preflight,
    bindings: &BTreeMap<String, String>,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Import, ImportFailure> {
    let format = parsed.format();
    let version_str = parsed.version();
    let mut report = BoundedReport::new(LossReport {
        format: format.as_wire().into(),
        format_version: version_str.to_owned(),
        source_digest: parsed.digest().to_owned(),
        losses: Vec::new(),
    });

    let Some((ver, had_v_prefix)) = parse_odcs_version(version_str) else {
        return Err(fail_import(
            Error::new(
                ErrorKind::UnsupportedVersion,
                "INTERCHANGE_ODCS_VERSION_UNSUPPORTED",
                "ODCS apiVersion is unsupported (supported: v3.1.x, v3.0.x, v2.2.x)",
            ),
            report.into(),
        ));
    };
    if !had_v_prefix {
        report.push(loss_entry(
            "/apiVersion".into(),
            "apiVersion",
            Disposition::Approximated,
            "ODCS_VERSION_NORMALIZED",
            "apiVersion lacked leading 'v' prefix required by ODCS v3 schema",
        ));
    }
    if ver == OdcsVersion::V2_2 {
        report.push(loss_entry(
            "/apiVersion".into(),
            "apiVersion",
            Disposition::Approximated,
            "ODCS_V2_2_COMPAT_IMPORT",
            "imported using ODCS v2.2.x backward compatibility mapping",
        ));
    }

    let root = parsed.document().as_object().ok_or_else(|| {
        fail_import(
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_DOCUMENT_INVALID",
                "ODCS document root must be an object",
            ),
            report.clone().into(),
        )
    })?;

    for key in root.keys() {
        let allowed = KNOWN_ROOT_KEYS.contains(&key.as_str())
            || (ver == OdcsVersion::V2_2 && V22_EXTRA_ROOT_KEYS.contains(&key.as_str()));
        if !allowed {
            return Err(fail_import(
                Error::new(
                    ErrorKind::Invalid,
                    "INTERCHANGE_ODCS_UNKNOWN_ROOT_KEY",
                    "ODCS root contains unknown key (additionalProperties is false)",
                ),
                report.into(),
            ));
        }
        if !HANDLED_ROOT_KEYS.contains(&key.as_str()) {
            report.push(loss_entry(
                format!("/{key}"),
                "root_key",
                Disposition::Dropped,
                "ODCS_ROOT_KEY_IGNORED",
                "ODCS root field has no typed AIKOQL ontology mapping",
            ));
        }
    }

    if opt_str(root, "kind").map_err(|e| fail_import(e, report.clone().into()))?
        != Some("DataContract")
    {
        return Err(fail_import(
            invalid_field("ODCS kind must be DataContract"),
            report.into(),
        ));
    }

    let id = opt_non_empty_str(root, "id")
        .map_err(|e| fail_import(e, report.clone().into()))?
        .ok_or_else(|| fail_import(invalid_field("ODCS id is required"), report.clone().into()))?;
    let contract_version = opt_non_empty_str(root, "version")
        .map_err(|e| fail_import(e, report.clone().into()))?
        .ok_or_else(|| {
            fail_import(
                invalid_field("ODCS version is required"),
                report.clone().into(),
            )
        })?;
    if opt_non_empty_str(root, "status")
        .map_err(|e| fail_import(e, report.clone().into()))?
        .is_none()
    {
        return Err(fail_import(
            invalid_field("ODCS status is required"),
            report.into(),
        ));
    }

    let root_custom = match opt_array(root, "customProperties")
        .map_err(|e| fail_import(e, report.clone().into()))?
    {
        None => BTreeMap::new(),
        Some(arr) => parse_custom_properties(arr, "", KNOWN_ROOT_CUSTOM_KEYS, &mut report)
            .map_err(|e| fail_import(e, report.clone().into()))?,
    };

    let namespace = match root_custom.get("aikoql.namespace") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
        Some(_) => {
            return Err(fail_import(
                invalid_field("aikoql.namespace must be a non-empty string"),
                report.into(),
            ));
        }
    }
    .or_else(|| {
        root.get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    })
    .unwrap_or(id)
    .to_owned();

    let schema_version = match root_custom.get("aikoql.schema_version") {
        None => None,
        Some(v) => {
            let sv = v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    fail_import(
                        invalid_field("aikoql.schema_version must be a positive integer"),
                        report.clone().into(),
                    )
                })?;
            Some(sv)
        }
    };

    let schema_arr = opt_array(root, "schema")
        .map_err(|e| fail_import(e, report.clone().into()))?
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            fail_import(
                invalid_field("ODCS schema must be a non-empty array"),
                report.clone().into(),
            )
        })?;

    let mut def = OntologyDef {
        namespace,
        version: contract_version.to_owned(),
        schema_version,
        ..OntologyDef::default()
    };

    // Pending v3.1 relationships: (mapping_idx, s_idx, p_idx, source_schema, source_col, to_str).
    let mut pending_rels: Vec<(usize, usize, usize, String, String, String)> = Vec::new();
    let mut schema_index: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();

    for (s_idx, s_val) in schema_arr.iter().enumerate() {
        let s_obj = s_val.as_object().ok_or_else(|| {
            fail_import(
                invalid_field("schema entry must be an object"),
                report.clone().into(),
            )
        })?;
        let schema_name = opt_non_empty_str(s_obj, "name")
            .map_err(|e| fail_import(e, report.clone().into()))?
            .ok_or_else(|| {
                fail_import(
                    invalid_field("schema entry requires non-empty name"),
                    report.clone().into(),
                )
            })?;
        if schema_index.contains_key(schema_name) {
            return Err(fail_import(
                invalid_field("duplicate schema name in ODCS document"),
                report.into(),
            ));
        }

        let Some(source) = bindings.get(schema_name).filter(|s| !s.trim().is_empty()) else {
            return Err(fail_import(
                Error::new(
                    ErrorKind::Invalid,
                    "INTERCHANGE_SOURCE_BINDING_MISSING",
                    "explicit source_bindings entry is required for every ODCS schema table",
                ),
                report.into(),
            ));
        };

        let physical_type = opt_non_empty_str(s_obj, "physicalName")
            .map_err(|e| fail_import(e, report.clone().into()))?
            .unwrap_or(schema_name)
            .to_owned();
        let class_name = opt_non_empty_str(s_obj, "businessName")
            .map_err(|e| fail_import(e, report.clone().into()))?
            .unwrap_or(schema_name)
            .to_owned();
        let description = opt_str(s_obj, "description")
            .map_err(|e| fail_import(e, report.clone().into()))?
            .map(str::to_owned);

        let schema_custom = match opt_array(s_obj, "customProperties")
            .map_err(|e| fail_import(e, report.clone().into()))?
        {
            None => BTreeMap::new(),
            Some(arr) => parse_custom_properties(
                arr,
                &format!("/schema/{s_idx}"),
                KNOWN_SCHEMA_CUSTOM_KEYS,
                &mut report,
            )
            .map_err(|e| fail_import(e, report.clone().into()))?,
        };

        let custom_opt_str = |key: &str| -> Result<Option<String>, Error> {
            match schema_custom.get(key) {
                None => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(invalid_field("aikoql custom property must be a string")),
            }
        };

        let storage = match custom_opt_str("aikoql.storage")
            .map_err(|e| fail_import(e, report.clone().into()))?
        {
            Some(s) if is_valid_storage(&s) => s,
            Some(_) => {
                return Err(fail_import(
                    invalid_field("aikoql.storage must be materialized, federated, or cached"),
                    report.into(),
                ));
            }
            None => String::new(),
        };
        let allow_duplicates = match schema_custom.get("aikoql.allow_duplicates") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(fail_import(
                    invalid_field("aikoql.allow_duplicates must be a boolean"),
                    report.into(),
                ));
            }
        };
        let watermark = custom_opt_str("aikoql.watermark")
            .map_err(|e| fail_import(e, report.clone().into()))?;
        let authority = custom_opt_str("aikoql.authority")
            .map_err(|e| fail_import(e, report.clone().into()))?;
        let domain =
            custom_opt_str("aikoql.domain").map_err(|e| fail_import(e, report.clone().into()))?;
        let classification = custom_opt_str("aikoql.classification")
            .map_err(|e| fail_import(e, report.clone().into()))?;
        let sensitivity = custom_opt_str("aikoql.sensitivity")
            .map_err(|e| fail_import(e, report.clone().into()))?;

        let props_arr = opt_array(s_obj, "properties")
            .map_err(|e| fail_import(e, report.clone().into()))?
            .ok_or_else(|| {
                fail_import(
                    invalid_field("schema entry requires properties array"),
                    report.clone().into(),
                )
            })?;

        let mut class_props = Vec::new();
        let mut property_map = BTreeMap::new();
        let mut pk_cols: Vec<((u8, usize), String)> = Vec::new();
        let mut seen_pk_pos = BTreeSet::<usize>::new();
        let mut physical_cols = BTreeSet::<String>::new();
        let mut canonical_cols = BTreeSet::<String>::new();

        let mapping_idx = def.mappings.len();

        for (p_idx, p_val) in props_arr.iter().enumerate() {
            let p_obj = p_val.as_object().ok_or_else(|| {
                fail_import(
                    invalid_field("property entry must be an object"),
                    report.clone().into(),
                )
            })?;
            let col_name = opt_non_empty_str(p_obj, "name")
                .map_err(|e| fail_import(e, report.clone().into()))?
                .ok_or_else(|| {
                    fail_import(
                        invalid_field("property requires non-empty name"),
                        report.clone().into(),
                    )
                })?;
            if !physical_cols.insert(col_name.to_owned()) {
                return Err(fail_import(
                    invalid_field("duplicate property name in schema"),
                    report.into(),
                ));
            }

            let canonical = opt_non_empty_str(p_obj, "businessName")
                .map_err(|e| fail_import(e, report.clone().into()))?
                .unwrap_or(col_name)
                .to_owned();
            if !canonical_cols.insert(canonical.clone()) {
                return Err(fail_import(
                    invalid_field("duplicate canonical businessName in schema"),
                    report.into(),
                ));
            }
            if canonical != col_name {
                property_map.insert(col_name.to_owned(), canonical.clone());
            }

            let logical = opt_non_empty_str(p_obj, "logicalType")
                .map_err(|e| fail_import(e, report.clone().into()))?
                .ok_or_else(|| {
                    fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_ODCS_TYPE_INVALID",
                            "property requires logicalType",
                        ),
                        report.clone().into(),
                    )
                })?;
            let Some((value_type, approx)) = logical_to_value_type(logical) else {
                return Err(fail_import(
                    Error::new(
                        ErrorKind::Invalid,
                        "INTERCHANGE_ODCS_TYPE_INVALID",
                        "unsupported ODCS logicalType",
                    ),
                    report.into(),
                ));
            };
            if approx {
                report.push(loss_entry(
                    format!("/schema/{schema_name}/properties/{col_name}/logicalType"),
                    "property_type",
                    Disposition::Approximated,
                    "ODCS_TYPE_APPROXIMATED",
                    "ODCS object/array logicalType mapped to AIKOQL Json",
                ));
            }

            // Report unmapped v2.2 legacy fields if present.
            if ver == OdcsVersion::V2_2 {
                for legacy in [
                    "dataGranularity",
                    "criticalDataElementStatus",
                    "sampleValues",
                ] {
                    if p_obj.contains_key(legacy) {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/{legacy}"),
                            legacy,
                            Disposition::Dropped,
                            "ODCS_V2_2_FIELD_IGNORED",
                            "v2.2 legacy metadata field has no typed AIKOQL property equivalent",
                        ));
                    }
                }
            }

            let req_opt =
                opt_bool(p_obj, "required").map_err(|e| fail_import(e, report.clone().into()))?;
            let is_null_opt = if ver == OdcsVersion::V2_2 {
                opt_bool(p_obj, "isNullable").map_err(|e| fail_import(e, report.clone().into()))?
            } else {
                None
            };
            let required = match (req_opt, is_null_opt) {
                (Some(r), Some(n)) => {
                    if r != !n {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/isNullable"),
                            "isNullable",
                            Disposition::Approximated,
                            "ODCS_V2_2_FIELD_CONFLICT",
                            "required and v2.2 isNullable disagreed; kept required",
                        ));
                    }
                    r
                }
                (Some(r), None) => r,
                (None, Some(n)) => {
                    report.push(loss_entry(
                        format!("/schema/{schema_name}/properties/{col_name}/isNullable"),
                        "isNullable",
                        Disposition::Approximated,
                        "ODCS_V2_2_FIELD_NORMALIZED",
                        "v2.2 isNullable mapped to required = !isNullable",
                    ));
                    !n
                }
                (None, None) => false,
            };

            let pk_opt =
                opt_bool(p_obj, "primaryKey").map_err(|e| fail_import(e, report.clone().into()))?;
            let v22_pk_opt = if ver == OdcsVersion::V2_2 {
                opt_bool(p_obj, "isPrimaryKey")
                    .map_err(|e| fail_import(e, report.clone().into()))?
            } else {
                None
            };
            let is_pk = match (pk_opt, v22_pk_opt) {
                (Some(p), Some(vp)) => {
                    if p != vp {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/isPrimaryKey"),
                            "isPrimaryKey",
                            Disposition::Approximated,
                            "ODCS_V2_2_FIELD_CONFLICT",
                            "primaryKey and v2.2 isPrimaryKey disagreed; kept primaryKey",
                        ));
                    }
                    p
                }
                (Some(p), None) => p,
                (None, Some(vp)) => {
                    report.push(loss_entry(
                        format!("/schema/{schema_name}/properties/{col_name}/isPrimaryKey"),
                        "isPrimaryKey",
                        Disposition::Approximated,
                        "ODCS_V2_2_FIELD_NORMALIZED",
                        "v2.2 isPrimaryKey mapped to primaryKey",
                    ));
                    vp
                }
                (None, None) => false,
            };

            if is_pk {
                let sort_key = match p_obj.get("primaryKeyPosition") {
                    Some(v) => {
                        let p = v
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|&n| n > 0)
                            .ok_or_else(|| {
                                fail_import(
                                    invalid_field("primaryKeyPosition must be a positive integer"),
                                    report.clone().into(),
                                )
                            })?;
                        if !seen_pk_pos.insert(p) {
                            return Err(fail_import(
                                invalid_field("duplicate primaryKeyPosition in schema"),
                                report.into(),
                            ));
                        }
                        (0u8, p)
                    }
                    None => (1u8, p_idx),
                };
                pk_cols.push((sort_key, col_name.to_owned()));
            }

            let uniq_opt =
                opt_bool(p_obj, "unique").map_err(|e| fail_import(e, report.clone().into()))?;
            let v22_uniq_opt = if ver == OdcsVersion::V2_2 {
                opt_bool(p_obj, "isUnique").map_err(|e| fail_import(e, report.clone().into()))?
            } else {
                None
            };
            let is_unique = match (uniq_opt, v22_uniq_opt) {
                (Some(u), Some(vu)) => {
                    if u != vu {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/isUnique"),
                            "isUnique",
                            Disposition::Approximated,
                            "ODCS_V2_2_FIELD_CONFLICT",
                            "unique and v2.2 isUnique disagreed; kept unique",
                        ));
                    }
                    u
                }
                (Some(u), None) => u,
                (None, Some(vu)) => {
                    report.push(loss_entry(
                        format!("/schema/{schema_name}/properties/{col_name}/isUnique"),
                        "isUnique",
                        Disposition::Approximated,
                        "ODCS_V2_2_FIELD_NORMALIZED",
                        "v2.2 isUnique mapped to unique",
                    ));
                    vu
                }
                (None, None) => false,
            };

            if is_unique {
                def.constraints.push(ConstraintDef {
                    id: format!("odcs_unique_{s_idx}_{p_idx}"),
                    check: ConstraintCheck::Unique {
                        class: class_name.clone(),
                        properties: vec![canonical.clone()],
                    },
                    severity: ConstraintSeverity::Error,
                    status: DefinitionStatus::Draft,
                });
            }

            let prop_classification = opt_str(p_obj, "classification")
                .map_err(|e| fail_import(e, report.clone().into()))?
                .map(str::to_owned);

            if let Some(existing) = def.property_defs.get(&canonical) {
                if existing.value_type != value_type {
                    return Err(fail_import(
                        Error::new(
                            ErrorKind::Invalid,
                            "INTERCHANGE_ODCS_TYPE_CONFLICT",
                            "property declared with conflicting logicalType across schemas",
                        ),
                        report.into(),
                    ));
                }
                if existing.required != required || existing.classification != prop_classification {
                    report.push(loss_entry(
                        format!("/schema/{schema_name}/properties/{col_name}"),
                        "shared_property",
                        Disposition::Approximated,
                        "ODCS_SHARED_PROPERTY_CONFLICT",
                        "shared canonical property had differing required/classification across schemas; kept first definition",
                    ));
                }
            } else {
                def.property_defs.insert(
                    canonical.clone(),
                    PropertyDef {
                        name: canonical.clone(),
                        value_type: value_type.to_owned(),
                        required,
                        nullable: !required,
                        classification: prop_classification,
                        ..PropertyDef::default()
                    },
                );
            }
            class_props.push(canonical.clone());

            if let Some(qualities) =
                opt_array(p_obj, "quality").map_err(|e| fail_import(e, report.clone().into()))?
            {
                for (q_idx, q) in qualities.iter().enumerate() {
                    let valid_vals = q
                        .get("arguments")
                        .and_then(|a| a.get("validValues"))
                        .and_then(Value::as_array);
                    if let Some(vals) = valid_vals {
                        let parsed_vals: Option<Vec<String>> =
                            vals.iter().map(|v| v.as_str().map(str::to_owned)).collect();
                        if let Some(values) = parsed_vals.filter(|v| !v.is_empty()) {
                            def.constraints.push(ConstraintDef {
                                id: format!("odcs_allowed_{s_idx}_{p_idx}_{q_idx}"),
                                check: ConstraintCheck::AllowedValues {
                                    property: SemanticRef::Property {
                                        class: class_name.clone(),
                                        property: canonical.clone(),
                                    },
                                    values,
                                },
                                severity: ConstraintSeverity::Error,
                                status: DefinitionStatus::Draft,
                            });
                        } else {
                            report.push(loss_entry(
                                format!(
                                    "/schema/{schema_name}/properties/{col_name}/quality/{q_idx}"
                                ),
                                "quality",
                                Disposition::Dropped,
                                "ODCS_QUALITY_RULE_IGNORED",
                                "validValues must be a non-empty array of strings",
                            ));
                        }
                    } else {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/quality/{q_idx}"),
                            "quality",
                            Disposition::Dropped,
                            "ODCS_QUALITY_RULE_IGNORED",
                            "quality rule has no typed AIKOQL constraint equivalent",
                        ));
                    }
                }
            }

            if let Some(opts) = opt_object(p_obj, "logicalTypeOptions")
                .map_err(|e| fail_import(e, report.clone().into()))?
            {
                let parse_bound = |key: &str| -> Result<Option<String>, ImportFailure> {
                    match opts.get(key) {
                        None => Ok(None),
                        Some(v) => v
                            .as_f64()
                            .filter(|n| n.is_finite())
                            .map(|n| Some(n.to_string()))
                            .ok_or_else(|| {
                                fail_import(
                                    invalid_field(
                                        "logicalTypeOptions bound must be a finite number",
                                    ),
                                    report.clone().into(),
                                )
                            }),
                    }
                };
                let min = parse_bound("minimum")?;
                let max = parse_bound("maximum")?;
                for key in opts.keys() {
                    if key != "minimum" && key != "maximum" {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/logicalTypeOptions/{key}"),
                            "logical_type_option",
                            Disposition::Dropped,
                            "ODCS_LOGICAL_TYPE_OPTION_IGNORED",
                            "logicalTypeOptions key has no typed AIKOQL constraint equivalent",
                        ));
                    }
                }
                if min.is_some() || max.is_some() {
                    def.constraints.push(ConstraintDef {
                        id: format!("odcs_range_{s_idx}_{p_idx}"),
                        check: ConstraintCheck::Range {
                            property: SemanticRef::Property {
                                class: class_name.clone(),
                                property: canonical.clone(),
                            },
                            min,
                            max,
                        },
                        severity: ConstraintSeverity::Error,
                        status: DefinitionStatus::Draft,
                    });
                }
            }

            if let Some(rels_val) = p_obj.get("relationships") {
                if ver != OdcsVersion::V3_1 {
                    return Err(fail_import(
                        Error::new(
                            ErrorKind::UnsupportedVersion,
                            "INTERCHANGE_ODCS_VERSION_UNSUPPORTED",
                            "properties[].relationships requires ODCS v3.1.0+",
                        ),
                        report.into(),
                    ));
                }
                let rels_arr = rels_val.as_array().ok_or_else(|| {
                    fail_import(
                        invalid_field("property relationships must be an array"),
                        report.clone().into(),
                    )
                })?;
                for r in rels_arr {
                    let r_obj = r.as_object().ok_or_else(|| {
                        fail_import(
                            invalid_field("relationship entry must be an object"),
                            report.clone().into(),
                        )
                    })?;
                    let r_type = opt_str(r_obj, "type")
                        .map_err(|e| fail_import(e, report.clone().into()))?
                        .unwrap_or("");
                    if r_type != "foreignKey" {
                        report.push(loss_entry(
                            format!("/schema/{schema_name}/properties/{col_name}/relationships"),
                            "relationship",
                            Disposition::Dropped,
                            "ODCS_RELATIONSHIP_TYPE_UNSUPPORTED",
                            "only foreignKey relationships are imported",
                        ));
                        continue;
                    }
                    let to = opt_non_empty_str(r_obj, "to")
                        .map_err(|_| {
                            fail_import(
                                Error::new(
                                    ErrorKind::Invalid,
                                    "INTERCHANGE_ODCS_RELATIONSHIP_INVALID",
                                    "foreignKey relationship requires non-empty string 'to'",
                                ),
                                report.clone().into(),
                            )
                        })?
                        .ok_or_else(|| {
                            fail_import(
                                Error::new(
                                    ErrorKind::Invalid,
                                    "INTERCHANGE_ODCS_RELATIONSHIP_INVALID",
                                    "foreignKey relationship requires non-empty string 'to'",
                                ),
                                report.clone().into(),
                            )
                        })?;
                    pending_rels.push((
                        mapping_idx,
                        s_idx,
                        p_idx,
                        schema_name.to_owned(),
                        col_name.to_owned(),
                        to.to_owned(),
                    ));
                }
            }
        }

        pk_cols.sort_by_key(|(k, _)| *k);
        let identity: Vec<String> = pk_cols.into_iter().map(|(_, col)| col).collect();

        // Support multiple mappings targeting the same class cleanly.
        if let Some(existing_cls) = def.classes.get_mut(&class_name) {
            for prop in class_props {
                if !existing_cls.properties.contains(&prop) {
                    existing_cls.properties.push(prop);
                }
            }
            if existing_cls.description.is_none() {
                existing_cls.description = description;
            }
            if existing_cls.domain.is_none() {
                existing_cls.domain = domain.clone();
            }
            if existing_cls.classification.is_none() {
                existing_cls.classification = classification.clone();
            }
            if existing_cls.sensitivity.is_none() {
                existing_cls.sensitivity = sensitivity.clone();
            }
        } else {
            def.classes.insert(
                class_name.clone(),
                ClassDef {
                    name: class_name.clone(),
                    description,
                    properties: class_props,
                    domain: domain.clone(),
                    classification: classification.clone(),
                    sensitivity: sensitivity.clone(),
                    ..ClassDef::default()
                },
            );
        }

        def.mappings.push(MappingEntry {
            source: source.clone(),
            physical_type,
            class: class_name,
            property_map,
            identity,
            storage,
            watermark,
            allow_duplicates,
            authority,
            domain,
            classification,
            sensitivity,
            ..MappingEntry::default()
        });

        schema_index.insert(schema_name.to_owned(), (mapping_idx, physical_cols));
    }

    // Pass 2: resolve v3.1 foreignKey relationships strictly with collision-free names.
    for (src_idx, s_idx, p_idx, _src_schema, src_col, to) in pending_rels {
        let mut parts = to.split('.');
        let (Some(tgt_schema), Some(tgt_col), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(fail_import(
                Error::new(
                    ErrorKind::Invalid,
                    "INTERCHANGE_ODCS_RELATIONSHIP_INVALID",
                    "foreignKey relationship 'to' must be 'schema.property'",
                ),
                report.into(),
            ));
        };
        let Some(&(tgt_idx, ref tgt_cols)) = schema_index.get(tgt_schema) else {
            return Err(fail_import(
                Error::new(
                    ErrorKind::Invalid,
                    "INTERCHANGE_ODCS_RELATIONSHIP_INVALID",
                    "foreignKey relationship target schema not found in document",
                ),
                report.into(),
            ));
        };
        if !tgt_cols.contains(tgt_col) {
            return Err(fail_import(
                Error::new(
                    ErrorKind::Invalid,
                    "INTERCHANGE_ODCS_RELATIONSHIP_INVALID",
                    "foreignKey relationship target property not found in target schema",
                ),
                report.into(),
            ));
        }
        let target_source = def.mappings[tgt_idx].source.clone();
        let target_type = def.mappings[tgt_idx].physical_type.clone();
        let target_class = def.mappings[tgt_idx].class.clone();
        let src_class = def.mappings[src_idx].class.clone();
        let base_rel = format!("fk_{s_idx}_{p_idx}_to_{tgt_idx}_{tgt_col}");
        let mut rel_name = base_rel.clone();
        let mut suffix = 2usize;
        while def
            .relationships
            .contains_key(&(rel_name.clone(), Some(src_class.clone())))
        {
            rel_name = format!("{base_rel}_{suffix}");
            suffix += 1;
        }
        def.mappings[src_idx].links.push(LinkDef {
            name: rel_name.clone(),
            column: src_col,
            target_source,
            target_type,
            target_column: tgt_col.to_owned(),
            ..LinkDef::default()
        });
        def.relationships.insert(
            (rel_name.clone(), Some(src_class.clone())),
            RelDef {
                name: rel_name,
                domain: Some(src_class),
                range: Some(target_class),
                ..RelDef::default()
            },
        );
    }

    // Parse slaProperties[] freshness -> mapping.ttl_secs without clobbering element overrides.
    if let Some(slas) =
        opt_array(root, "slaProperties").map_err(|e| fail_import(e, report.clone().into()))?
    {
        let mut element_sla_seen = BTreeSet::<usize>::new();
        let mut global_freshness: Option<u64> = None;
        for (idx, sla) in slas.iter().enumerate() {
            let sla_obj = sla.as_object().ok_or_else(|| {
                fail_import(
                    invalid_field("slaProperties entry must be an object"),
                    report.clone().into(),
                )
            })?;
            let prop = opt_str(sla_obj, "property")
                .map_err(|e| fail_import(e, report.clone().into()))?
                .unwrap_or("");
            if prop != "freshness" {
                report.push(loss_entry(
                    format!("/slaProperties/{idx}"),
                    "sla",
                    Disposition::Dropped,
                    "ODCS_SLA_IGNORED",
                    "only freshness SLA maps to mapping ttl_secs",
                ));
                continue;
            }
            let val = sla_obj
                .get("value")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .ok_or_else(|| {
                    fail_import(
                        invalid_field("freshness SLA value must be a positive integer"),
                        report.clone().into(),
                    )
                })?;
            let unit = opt_str(sla_obj, "unit")
                .map_err(|e| fail_import(e, report.clone().into()))?
                .unwrap_or("s");
            let mult: u64 = match unit {
                "s" | "sec" | "seconds" => 1,
                "m" | "min" | "minutes" => 60,
                "h" | "hr" | "hours" => 3600,
                "d" | "day" | "days" => 86_400,
                _ => {
                    report.push(loss_entry(
                        format!("/slaProperties/{idx}/unit"),
                        "sla_unit",
                        Disposition::Dropped,
                        "ODCS_SLA_UNIT_UNSUPPORTED",
                        "unsupported freshness SLA unit",
                    ));
                    continue;
                }
            };
            let secs = val.checked_mul(mult).ok_or_else(|| {
                fail_import(
                    invalid_field("freshness SLA value overflows u64 seconds"),
                    report.clone().into(),
                )
            })?;
            if let Some(elem) = opt_non_empty_str(sla_obj, "element")
                .map_err(|e| fail_import(e, report.clone().into()))?
            {
                if let Some(&(m_idx, _)) = schema_index.get(elem) {
                    if !element_sla_seen.insert(m_idx) {
                        return Err(fail_import(
                            invalid_field("duplicate freshness SLA for same schema element"),
                            report.into(),
                        ));
                    }
                    if def.mappings[m_idx].storage() == "cached" {
                        def.mappings[m_idx].ttl_secs = Some(secs);
                    } else {
                        report.push(loss_entry(
                            format!("/slaProperties/{idx}"),
                            "sla",
                            Disposition::Dropped,
                            "ODCS_SLA_IGNORED",
                            "freshness SLA only maps to ttl_secs on cached mappings",
                        ));
                    }
                } else {
                    report.push(loss_entry(
                        format!("/slaProperties/{idx}/element"),
                        "sla",
                        Disposition::Dropped,
                        "ODCS_SLA_ELEMENT_UNKNOWN",
                        "SLA element names no schema in this contract",
                    ));
                }
            } else {
                if global_freshness.is_some() {
                    return Err(fail_import(
                        invalid_field("duplicate global freshness SLA"),
                        report.into(),
                    ));
                }
                global_freshness = Some(secs);
            }
        }
        if let Some(secs) = global_freshness {
            for (m_idx, m) in def.mappings.iter_mut().enumerate() {
                if !element_sla_seen.contains(&m_idx) {
                    if m.storage() == "cached" {
                        m.ttl_secs = Some(secs);
                    } else {
                        report.push(loss_entry(
                            format!("/slaProperties/global/{m_idx}"),
                            "sla",
                            Disposition::Dropped,
                            "ODCS_SLA_IGNORED",
                            "global freshness SLA only maps to ttl_secs on cached mappings",
                        ));
                    }
                }
            }
        }
    }

    if def.validate().is_err() {
        return Err(fail_import(
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_ONTOLOGY_INVALID",
                "imported ontology failed validation",
            ),
            report.into(),
        ));
    }
    super::check_import_mapping_keys(&def)
        .map_err(|err| fail_import(err, report.clone().into()))?;
    if report.overflow() {
        return Err(fail_import(
            Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_OUTPUT_TOO_LARGE",
                "conversion loss report exceeds byte limit",
            ),
            report.into(),
        ));
    }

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

    fn sample_ontology() -> PropertyMap {
        let mut def = OntologyDef {
            namespace: "nyc.city".into(),
            version: "1.2.0".into(),
            schema_version: Some(2),
            ..OntologyDef::default()
        };
        def.classes.insert(
            "Agency".into(),
            ClassDef {
                name: "Agency".into(),
                description: Some("City agency".into()),
                properties: vec!["agency_id".into(), "agency_name".into()],
                domain: Some("gov".into()),
                ..ClassDef::default()
            },
        );
        def.classes.insert(
            "Request".into(),
            ClassDef {
                name: "Request".into(),
                properties: vec![
                    "tenant_id".into(),
                    "request_id".into(),
                    "agency_id".into(),
                    "status".into(),
                    "score".into(),
                    "payload".into(),
                ],
                ..ClassDef::default()
            },
        );
        def.property_defs.insert(
            "agency_id".into(),
            PropertyDef {
                name: "agency_id".into(),
                value_type: "Text".into(),
                required: true,
                nullable: false,
                ..PropertyDef::default()
            },
        );
        def.property_defs.insert(
            "agency_name".into(),
            PropertyDef {
                name: "agency_name".into(),
                value_type: "Text".into(),
                required: true,
                nullable: false,
                classification: Some("public".into()),
                ..PropertyDef::default()
            },
        );
        def.property_defs.insert(
            "tenant_id".into(),
            PropertyDef {
                name: "tenant_id".into(),
                value_type: "Text".into(),
                required: true,
                nullable: false,
                ..PropertyDef::default()
            },
        );
        def.property_defs.insert(
            "request_id".into(),
            PropertyDef {
                name: "request_id".into(),
                value_type: "Int".into(),
                required: true,
                nullable: false,
                ..PropertyDef::default()
            },
        );
        def.property_defs.insert(
            "status".into(),
            PropertyDef {
                name: "status".into(),
                value_type: "Text".into(),
                required: false,
                nullable: true,
                ..PropertyDef::default()
            },
        );
        def.property_defs.insert(
            "score".into(),
            PropertyDef {
                name: "score".into(),
                value_type: "Float".into(),
                required: false,
                nullable: true,
                ..PropertyDef::default()
            },
        );
        def.property_defs.insert(
            "payload".into(),
            PropertyDef {
                name: "payload".into(),
                value_type: "Json".into(),
                required: false,
                nullable: true,
                ..PropertyDef::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "agencies".into(),
            class: "Agency".into(),
            identity: vec!["agency_id".into()],
            storage: "federated".into(),
            ..MappingEntry::default()
        });
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "requests".into(),
            class: "Request".into(),
            identity: vec!["tenant_id".into(), "request_id".into()],
            storage: "cached".into(),
            ttl_secs: Some(300),
            watermark: Some("updated_at".into()),
            links: vec![LinkDef {
                name: "fk_req_agency".into(),
                column: "agency_id".into(),
                target_source: "pg".into(),
                target_type: "agencies".into(),
                target_column: "agency_id".into(),
                ..LinkDef::default()
            }],
            ..MappingEntry::default()
        });
        def.constraints.push(ConstraintDef {
            id: "c_status".into(),
            check: ConstraintCheck::AllowedValues {
                property: SemanticRef::Property {
                    class: "Request".into(),
                    property: "status".into(),
                },
                values: vec!["open".into(), "closed".into()],
            },
            severity: ConstraintSeverity::Error,
            status: DefinitionStatus::Draft,
        });
        def.constraints.push(ConstraintDef {
            id: "c_score".into(),
            check: ConstraintCheck::Range {
                property: SemanticRef::Property {
                    class: "Request".into(),
                    property: "score".into(),
                },
                min: Some("0".into()),
                max: Some("100".into()),
            },
            severity: ConstraintSeverity::Error,
            status: DefinitionStatus::Draft,
        });
        def.constraints.push(ConstraintDef {
            id: "c_agency_unique".into(),
            check: ConstraintCheck::Unique {
                class: "Agency".into(),
                properties: vec!["agency_name".into()],
            },
            severity: ConstraintSeverity::Error,
            status: DefinitionStatus::Draft,
        });
        def.to_property_map()
    }

    #[test]
    fn odcs_3_1_export_and_import_round_trip() {
        let props = sample_ontology();
        let exported = export(&props, Format::Odcs31, true, false).unwrap();
        assert_eq!(exported.document["apiVersion"], "v3.1.0");
        assert_eq!(exported.document["kind"], "DataContract");
        assert!(exported.document.get("x-aikoql").is_none());

        let yaml_exported = export_yaml(&props, Format::Odcs31, true, false).unwrap();
        let yaml_str = yaml_exported.document.as_str().unwrap();
        assert!(yaml_str.contains("v3.1.0"));

        let preflight = preflight_import(Format::Odcs31, yaml_str).unwrap();
        let bindings = BTreeMap::from([
            ("agencies".into(), "pg".into()),
            ("requests".into(), "pg".into()),
        ]);
        let imported = import(&preflight, &bindings, true, false).unwrap();
        assert_eq!(imported.definition.schema_version, Some(2));
        let req_map = imported
            .definition
            .mappings
            .iter()
            .find(|m| m.physical_type == "requests")
            .unwrap();
        assert_eq!(req_map.identity, vec!["tenant_id", "request_id"]);
        assert_eq!(req_map.storage(), "cached");
        assert_eq!(req_map.ttl_secs, Some(300));
        assert_eq!(req_map.watermark.as_deref(), Some("updated_at"));
        assert_eq!(req_map.links.len(), 1);
        assert_eq!(req_map.links[0].target_type, "agencies");
    }

    #[test]
    fn odcs_3_0_export_drops_relationships_and_refuses_implicit_drop() {
        let props = sample_ontology();
        let err = export(&props, Format::Odcs30, true, false).unwrap_err();
        assert_eq!(err.error.kind, ErrorKind::LossRefused);
        let ok = export(&props, Format::Odcs30, true, true).unwrap();
        assert_eq!(ok.document["apiVersion"], "v3.0.0");
        assert!(ok
            .report
            .losses
            .iter()
            .any(|l| l.reason_code == "ODCS_3_0_RELATIONSHIPS_UNSUPPORTED"));
    }

    #[test]
    fn odcs_v2_2_backward_compat_import() {
        let doc = r#"
apiVersion: v2.2.2
kind: DataContract
id: legacy-contract
name: Legacy
version: 1.0.0
status: active
schema:
  - name: citizens
    properties:
      - name: citizen_id
        logicalType: string
        isNullable: false
        isPrimaryKey: true
      - name: email
        logicalType: string
        isNullable: true
        isUnique: true
"#;
        let preflight = preflight_import(Format::Odcs31, doc).unwrap();
        assert_eq!(preflight.version(), "v2.2.2");
        let bindings = BTreeMap::from([("citizens".into(), "sqlite".into())]);
        let imported = import(&preflight, &bindings, true, false).unwrap();
        let m = &imported.definition.mappings[0];
        assert_eq!(m.identity, vec!["citizen_id"]);
        assert!(imported.definition.property_defs["citizen_id"].required);
        assert!(!imported.definition.property_defs["email"].required);
        assert!(imported.definition.constraints.iter().any(|c| {
            matches!(&c.check, ConstraintCheck::Unique { properties, .. } if properties == &["email"])
        }));
    }

    #[test]
    fn odcs_rejects_too_old_version_and_unknown_root_key() {
        let old = "apiVersion: v2.1.0\nkind: DataContract\nid: x\nversion: 1.0.0\nstatus: active\nschema: []\n";
        let err = preflight_import(Format::Odcs31, old).err().unwrap();
        assert_eq!(err.kind, ErrorKind::UnsupportedVersion);

        let unknown_key = r#"
apiVersion: v3.1.0
kind: DataContract
id: x
version: 1.0.0
status: active
x-aikoql: forbidden
schema:
  - name: t
    properties:
      - name: id
        logicalType: string
"#;
        let preflight = preflight_import(Format::Odcs31, unknown_key).unwrap();
        let bindings = BTreeMap::from([("t".into(), "pg".into())]);
        let err = import(&preflight, &bindings, true, true).unwrap_err();
        assert_eq!(err.error.code, "INTERCHANGE_ODCS_UNKNOWN_ROOT_KEY");
    }

    #[test]
    fn odcs_rejects_ambiguous_or_missing_relationship_target() {
        let doc = r#"
apiVersion: v3.1.0
kind: DataContract
id: bad-rel
version: 1.0.0
status: active
schema:
  - name: orders
    properties:
      - name: customer_id
        logicalType: string
        relationships:
          - type: foreignKey
            to: missing_table.id
"#;
        let preflight = preflight_import(Format::Odcs31, doc).unwrap();
        let bindings = BTreeMap::from([("orders".into(), "pg".into())]);
        let err = import(&preflight, &bindings, true, true).unwrap_err();
        assert_eq!(err.error.code, "INTERCHANGE_ODCS_RELATIONSHIP_INVALID");
    }

    #[test]
    fn red_team_required_constraint_exported_and_reported() {
        let mut def = OntologyDef {
            namespace: "rt".into(),
            version: "1.0.0".into(),
            ..OntologyDef::default()
        };
        def.classes.insert(
            "Item".into(),
            ClassDef {
                name: "Item".into(),
                properties: vec!["code".into()],
                ..ClassDef::default()
            },
        );
        def.property_defs.insert(
            "code".into(),
            PropertyDef {
                name: "code".into(),
                value_type: "Text".into(),
                required: false,
                nullable: true,
                ..PropertyDef::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "items".into(),
            class: "Item".into(),
            ..MappingEntry::default()
        });
        def.constraints.push(ConstraintDef {
            id: "c_req".into(),
            check: ConstraintCheck::Required {
                property: SemanticRef::Property {
                    class: "Item".into(),
                    property: "code".into(),
                },
            },
            severity: ConstraintSeverity::Error,
            status: DefinitionStatus::Draft,
        });
        let props = def.to_property_map();
        let err = export(&props, Format::Odcs31, false, false).unwrap_err();
        assert_eq!(err.error.kind, ErrorKind::LossRefused);
        let ok = export(&props, Format::Odcs31, true, false).unwrap();
        assert_eq!(ok.document["schema"][0]["properties"][0]["required"], true);
        assert!(ok
            .report
            .losses
            .iter()
            .any(|l| l.reason_code == "ODCS_CONSTRAINT_APPROXIMATED"));
    }

    #[test]
    fn red_team_multi_mapping_per_class_round_trips_and_dotted_fk_reports_loss() {
        let mut def = OntologyDef {
            namespace: "rt".into(),
            version: "1.0.0".into(),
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
                value_type: "Text".into(),
                required: true,
                nullable: false,
                ..PropertyDef::default()
            },
        );
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "orders_v1".into(),
            class: "Order".into(),
            ..MappingEntry::default()
        });
        def.mappings.push(MappingEntry {
            source: "pg".into(),
            physical_type: "orders_v2".into(),
            class: "Order".into(),
            ..MappingEntry::default()
        });
        let props = def.to_property_map();
        let exported = export(&props, Format::Odcs31, true, true).unwrap();
        let preflight = preflight_import(Format::Odcs31, &exported.document.to_string()).unwrap();
        let bindings = BTreeMap::from([
            ("pg_orders_v1".into(), "pg".into()),
            ("pg_orders_v2".into(), "pg".into()),
        ]);
        let imported = import(&preflight, &bindings, true, true).unwrap();
        assert_eq!(imported.definition.mappings.len(), 2);
        assert_eq!(imported.definition.classes.len(), 1);

        // Dotted target schema must report ODCS_LINK_TARGET_UNREPRESENTABLE instead of emitting broken `a.b.c`.
        def.mappings[0].physical_type = "public.orders_v1".into();
        def.mappings[1].links.push(LinkDef {
            name: "fk_dotted".into(),
            column: "id".into(),
            target_source: "pg".into(),
            target_type: "public.orders_v1".into(),
            target_column: "id".into(),
            ..LinkDef::default()
        });
        let dotted_exp = export(&def.to_property_map(), Format::Odcs31, true, true).unwrap();
        assert!(dotted_exp
            .report
            .losses
            .iter()
            .any(|l| l.reason_code == "ODCS_LINK_TARGET_UNREPRESENTABLE"));
    }

    #[test]
    fn red_team_malformed_types_and_fk_missing_to_fail_closed() {
        let bad_storage = r#"
apiVersion: v3.1.0
kind: DataContract
id: bad
version: 1.0.0
status: active
schema:
  - name: t
    customProperties:
      - property: aikoql.storage
        value: 123
    properties:
      - name: id
        logicalType: string
"#;
        let pre = preflight_import(Format::Odcs31, bad_storage).unwrap();
        let bindings = BTreeMap::from([("t".into(), "pg".into())]);
        assert_eq!(
            import(&pre, &bindings, true, true).unwrap_err().error.code,
            "INTERCHANGE_ODCS_INVALID"
        );

        let bad_fk = r#"
apiVersion: v3.1.0
kind: DataContract
id: bad
version: 1.0.0
status: active
schema:
  - name: t
    properties:
      - name: id
        logicalType: string
        relationships:
          - type: foreignKey
            to: 123
"#;
        let pre = preflight_import(Format::Odcs31, bad_fk).unwrap();
        assert_eq!(
            import(&pre, &bindings, true, true).unwrap_err().error.code,
            "INTERCHANGE_ODCS_RELATIONSHIP_INVALID"
        );

        let bad_req = r#"
apiVersion: v3.1.0
kind: DataContract
id: bad
version: 1.0.0
status: active
schema:
  - name: t
    properties:
      - name: id
        logicalType: string
        required: "true"
"#;
        let pre = preflight_import(Format::Odcs31, bad_req).unwrap();
        assert_eq!(
            import(&pre, &bindings, true, true).unwrap_err().error.code,
            "INTERCHANGE_ODCS_INVALID"
        );
    }

    #[test]
    fn red_team_multiple_fks_same_col_and_global_sla_precedence() {
        let doc = r#"
apiVersion: v3.1.0
kind: DataContract
id: multi-fk
version: 1.0.0
status: active
slaProperties:
  - property: freshness
    value: 60
    unit: s
    element: orders
  - property: freshness
    value: 300
    unit: s
schema:
  - name: users
    customProperties:
      - property: aikoql.storage
        value: cached
    properties:
      - name: id
        logicalType: string
      - name: alt_id
        logicalType: string
  - name: orders
    customProperties:
      - property: aikoql.storage
        value: cached
    properties:
      - name: ref_id
        logicalType: string
        relationships:
          - type: foreignKey
            to: users.id
          - type: foreignKey
            to: users.alt_id
"#;
        let pre = preflight_import(Format::Odcs31, doc).unwrap();
        let bindings = BTreeMap::from([
            ("users".into(), "pg".into()),
            ("orders".into(), "pg".into()),
        ]);
        let imp = import(&pre, &bindings, true, true).unwrap();
        assert_eq!(imp.definition.relationships.len(), 2);
        let orders_map = imp
            .definition
            .mappings
            .iter()
            .find(|m| m.physical_type == "orders")
            .unwrap();
        let users_map = imp
            .definition
            .mappings
            .iter()
            .find(|m| m.physical_type == "users")
            .unwrap();
        assert_eq!(orders_map.links.len(), 2);
        assert_eq!(orders_map.ttl_secs, Some(60));
        assert_eq!(users_map.ttl_secs, Some(300));
    }
}
