//! Ossie 0.3.0.dev0 document to ontology candidate conversion.
//! AikoQL extensions are trusted only after their portable projection is
//! checked against the caller's document. Bindings come only from the caller.

use super::{
    ossie, BoundedReport, Disposition, Error, ErrorKind, Format, LossEntry, LossReport, Preflight,
};
use aikoql_kernel::knowledge::definitions::{
    Aggregation, DefinitionStatus, MetricDef, OnEmpty, SemanticRef,
};
use aikoql_kernel::knowledge::kom::{PropertyMap, Value as KernelValue};
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal, MetricExpr};
use aikoql_kernel::knowledge::ontology::{
    Cardinality, ClassDef, LinkDef, MappingEntry, OntologyDef, PropertyDef, RelDef,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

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

fn invalid(code: &'static str, message: &'static str) -> Error {
    Error {
        kind: ErrorKind::Invalid,
        code,
        message,
    }
}

fn report(parsed: &Preflight) -> BoundedReport {
    BoundedReport::new(LossReport {
        format: Format::Ossie03.as_wire().into(),
        format_version: parsed.version.clone(),
        source_digest: parsed.digest.clone(),
        losses: Vec::new(),
    })
}

fn reject(parsed: &Preflight, error: Error) -> ImportFailure {
    ImportFailure {
        error,
        report: Box::new(report(parsed).into()),
    }
}

fn schema_valid(document: &Value) -> bool {
    static VALIDATOR: OnceLock<jsonschema::Validator> = OnceLock::new();
    let validator = VALIDATOR.get_or_init(|| {
        let schema: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/ossie-0.3.0.dev0-schema.json"
        ))
        .expect("vendored Ossie schema is valid JSON");
        jsonschema::validator_for(&schema).expect("vendored Ossie schema compiles")
    });
    validator.is_valid(document)
}

fn decode_map(value: &Value, depth: usize) -> Option<PropertyMap> {
    if depth > super::MAX_DEPTH {
        return None;
    }
    value
        .as_object()?
        .iter()
        .map(|(key, value)| Some((key.clone(), decode_value(value, depth + 1)?)))
        .collect()
}

fn decode_value(value: &Value, depth: usize) -> Option<KernelValue> {
    if depth > super::MAX_DEPTH {
        return None;
    }
    if value == "Null" {
        return Some(KernelValue::Null);
    }
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let (tag, inner) = object.iter().next()?;
    Some(match tag.as_str() {
        "Bool" => KernelValue::Bool(inner.as_bool()?),
        "Int" => KernelValue::Int(inner.as_i64()?),
        "FloatBits" => {
            let bits = inner.as_str()?;
            if bits.len() != 16 || !bits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            KernelValue::Float(f64::from_bits(u64::from_str_radix(bits, 16).ok()?))
        }
        "Text" => KernelValue::Text(inner.as_str()?.to_owned()),
        "Bytes" => KernelValue::Bytes(
            inner
                .as_array()?
                .iter()
                .map(|byte| u8::try_from(byte.as_u64()?).ok())
                .collect::<Option<Vec<_>>>()?,
        ),
        "List" => KernelValue::List(
            inner
                .as_array()?
                .iter()
                .map(|item| decode_value(item, depth + 1))
                .collect::<Option<Vec<_>>>()?,
        ),
        "Map" => KernelValue::Map(decode_map(inner, depth + 1)?),
        _ => return None,
    })
}

fn without_extensions(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(without_extensions).collect()),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| key.as_str() != "nonportable_extensions")
                .map(|(key, value)| (key.clone(), without_extensions(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn inventory_extensions(actual: &Value, projected: &Value, path: &str, report: &mut BoundedReport) {
    if report.overflow() {
        return;
    }
    match actual {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if report.overflow() {
                    break;
                }
                inventory_extensions(item, &projected[index], &format!("{path}/{index}"), report);
            }
        }
        Value::Object(object) => {
            for (key, value) in object {
                if report.overflow() {
                    break;
                }
                if key == "nonportable_extensions" {
                    if let Some(items) = value.as_array() {
                        // Count each projected extension once; a repeated
                        // prefix scan makes a bounded input quadratic.
                        let mut remaining = BTreeMap::<String, usize>::new();
                        if let Some(expected) = projected.get(key).and_then(Value::as_array) {
                            for item in expected {
                                *remaining.entry(item.to_string()).or_default() += 1;
                            }
                        }
                        for (index, item) in items.iter().enumerate() {
                            if report.overflow() {
                                break;
                            }
                            let count = remaining.entry(item.to_string()).or_default();
                            let matched = *count > 0;
                            if matched {
                                *count -= 1;
                            }
                            if item["vendor_name"] != "AIKOQL" || !matched {
                                report.push(dropped(
                                    format!("{path}/{key}/{index}"),
                                    "extension",
                                    "VENDOR_EXTENSION_UNSUPPORTED",
                                    "vendor extension has no verified AikoQL mapping",
                                ));
                            }
                        }
                    }
                } else {
                    inventory_extensions(value, &projected[key], &format!("{path}/{key}"), report);
                }
            }
        }
        _ => {}
    }
}

fn report_skipped_constructs(
    value: &Value,
    path: &str,
    code: &str,
    explanation: &str,
    report: &mut BoundedReport,
) {
    if report.overflow() {
        return;
    }
    report.push(dropped(path.into(), "construct", code, explanation));
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if report.overflow() {
                    break;
                }
                report_skipped_constructs(
                    item,
                    &format!("{path}/{index}"),
                    code,
                    explanation,
                    report,
                );
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                if report.overflow() {
                    break;
                }
                let key = key.replace('~', "~0").replace('/', "~1");
                report_skipped_constructs(
                    item,
                    &format!("{path}/{key}"),
                    code,
                    explanation,
                    report,
                );
            }
        }
        _ => {}
    }
}

fn report_skipped_children(
    value: &Value,
    path: &str,
    code: &str,
    explanation: &str,
    report: &mut BoundedReport,
) {
    if report.overflow() {
        return;
    }
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if report.overflow() {
                    break;
                }
                report_skipped_constructs(
                    item,
                    &format!("{path}/{index}"),
                    code,
                    explanation,
                    report,
                );
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                if report.overflow() {
                    break;
                }
                let key = key.replace('~', "~0").replace('/', "~1");
                report_skipped_constructs(
                    item,
                    &format!("{path}/{key}"),
                    code,
                    explanation,
                    report,
                );
            }
        }
        _ => {}
    }
}

fn binding_loss(index: usize, code: &str, explanation: &str) -> LossEntry {
    LossEntry {
        path: format!("/datasets/{index}/source_binding"),
        construct: "source_binding".into(),
        disposition: Disposition::Unsupported,
        portable: false,
        reason_code: code.into(),
        explanation: explanation.into(),
    }
}

fn direct_identifier(expression: &Value) -> Option<String> {
    let sql = expression.get("sql")?.as_str()?;
    unquote_identifier(sql)
}

fn unquote_identifier(sql: &str) -> Option<String> {
    let inner = sql.strip_prefix('"')?.strip_suffix('"')?;
    let mut result = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '"' && chars.next() != Some('"') {
            return None;
        }
        result.push(ch);
    }
    (!result.is_empty()).then_some(result)
}

fn simple_metric_expression(
    sql: &str,
) -> Option<(
    AggFunc,
    String,
    MetricExpr,
    Vec<String>,
    Aggregation,
    OnEmpty,
)> {
    let (function, rest) = sql.split_once('(')?;
    let inner = rest.strip_suffix(')')?.trim();
    let (function, inner) = if function.trim().eq_ignore_ascii_case("COUNT") {
        match inner
            .get(..8)
            .filter(|keyword| keyword.eq_ignore_ascii_case("DISTINCT"))
            .and_then(|_| inner.get(8..))
            .filter(|tail| tail.starts_with(char::is_whitespace))
        {
            Some(arg) => ("COUNT DISTINCT", arg.trim_start()),
            None => ("COUNT", inner),
        }
    } else {
        (function, inner)
    };
    let (function, aggregation, on_empty) = match function.trim().to_ascii_uppercase().as_str() {
        "SUM" => (AggFunc::Sum, Aggregation::Additive, OnEmpty::Null),
        "COUNT" => (AggFunc::Count, Aggregation::Additive, OnEmpty::Zero),
        "COUNT DISTINCT" => (
            AggFunc::CountDistinct,
            Aggregation::NonAdditive,
            OnEmpty::Zero,
        ),
        "MIN" => (AggFunc::Min, Aggregation::NonAdditive, OnEmpty::Null),
        "MAX" => (AggFunc::Max, Aggregation::NonAdditive, OnEmpty::Null),
        "AVG" => (AggFunc::Avg, Aggregation::NonAdditive, OnEmpty::Null),
        _ => return None,
    };
    let mut parser = SqlMetricParser {
        sql: inner.as_bytes(),
        at: 0,
        nodes: 0,
        dataset: None,
        fields: Vec::new(),
    };
    let arg = parser.expression(0, 0)?;
    parser.space();
    (parser.at == parser.sql.len()).then_some((
        function,
        parser.dataset?,
        arg,
        parser.fields,
        aggregation,
        on_empty,
    ))
}

/// A bounded parser for the portable OSSIE_SQL_2026 arithmetic subset. It never evaluates SQL.
struct SqlMetricParser<'a> {
    sql: &'a [u8],
    at: usize,
    nodes: usize,
    dataset: Option<String>,
    fields: Vec<String>,
}

impl SqlMetricParser<'_> {
    fn space(&mut self) {
        while self.sql.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }
    fn quoted(&mut self) -> Option<String> {
        if self.sql.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        let mut out = Vec::new();
        loop {
            let byte = *self.sql.get(self.at)?;
            self.at += 1;
            if byte == b'"' {
                if self.sql.get(self.at) == Some(&b'"') {
                    self.at += 1;
                    out.push(b'"');
                } else {
                    break;
                }
            } else if byte != 0 {
                out.push(byte);
            } else {
                return None;
            }
        }
        (!out.is_empty())
            .then(|| String::from_utf8(out).ok())
            .flatten()
    }
    fn atom(&mut self, depth: usize) -> Option<MetricExpr> {
        self.space();
        if self.nodes >= 64 || depth >= 16 {
            return None;
        }
        self.nodes += 1;
        if self.sql.get(self.at) == Some(&b'(') {
            self.at += 1;
            let expression = self.expression(0, depth + 1)?;
            self.space();
            if self.sql.get(self.at) != Some(&b')') {
                return None;
            }
            self.at += 1;
            return Some(expression);
        }
        if self.sql.get(self.at) == Some(&b'"') {
            let dataset = self.quoted()?;
            if self.sql.get(self.at) != Some(&b'.') {
                return None;
            }
            self.at += 1;
            let field = self.quoted()?;
            if self
                .dataset
                .as_ref()
                .is_some_and(|existing| existing != &dataset)
            {
                return None;
            }
            self.dataset = Some(dataset.clone());
            self.fields.push(field.clone());
            return Some(MetricExpr::Property {
                class: dataset,
                property: field,
            });
        }
        let start = self.at;
        if self.sql.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        let digits = self.at;
        while self.sql.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        if self.at == digits {
            return None;
        }
        let mut decimal = false;
        if self.sql.get(self.at) == Some(&b'.') {
            decimal = true;
            self.at += 1;
            let fraction = self.at;
            while self.sql.get(self.at).is_some_and(u8::is_ascii_digit) {
                self.at += 1;
            }
            if self.at == fraction {
                return None;
            }
        }
        let token = std::str::from_utf8(&self.sql[start..self.at]).ok()?;
        let value = if decimal {
            Literal::Decimal(token.into())
        } else {
            Literal::Int(token.parse().ok()?)
        };
        Some(MetricExpr::Literal {
            value,
            unit: None,
            currency: None,
        })
    }
    fn expression(&mut self, min_prec: u8, depth: usize) -> Option<MetricExpr> {
        let mut left = self.atom(depth)?;
        loop {
            self.space();
            let (op, prec) = match self.sql.get(self.at) {
                Some(b'+') => (ArithOp::Add, 1),
                Some(b'-') => (ArithOp::Sub, 1),
                Some(b'*') => (ArithOp::Mul, 2),
                Some(b'/') => (ArithOp::Div, 2),
                _ => break,
            };
            if prec < min_prec {
                break;
            }
            self.at += 1;
            let right = self.expression(prec + 1, depth + 1)?;
            self.nodes += 1;
            if self.nodes > 64 {
                return None;
            }
            left = MetricExpr::Arith {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Some(left)
    }
}

fn numeric_shape(expr: &MetricExpr, def: &OntologyDef) -> Option<(bool, u32)> {
    match expr {
        MetricExpr::Property { property, .. } => {
            match def.property_defs.get(property)?.value_type.as_str() {
                "Int" => Some((false, 0)),
                "Float" => Some((true, 0)),
                _ => None,
            }
        }
        MetricExpr::Literal {
            value: Literal::Int(value),
            ..
        } if value.unsigned_abs() <= 1 << 53 => Some((false, 0)),
        MetricExpr::Literal {
            value: Literal::Decimal(value),
            ..
        } => {
            let digits = value.bytes().filter(u8::is_ascii_digit).count();
            let scale = value
                .split_once('.')
                .map_or(0, |(_, fraction)| fraction.len());
            (digits <= 38 && scale <= 38).then_some((false, scale as u32))
        }
        MetricExpr::Arith { op, left, right } => {
            let (left_float, left_scale) = numeric_shape(left, def)?;
            let (right_float, right_scale) = numeric_shape(right, def)?;
            if left_float != right_float {
                return None;
            }
            let scale = match op {
                ArithOp::Add | ArithOp::Sub => left_scale.max(right_scale),
                ArithOp::Mul => left_scale.checked_add(right_scale)?,
                ArithOp::Div => left_scale.max(right_scale).max(6),
            };
            (scale <= 38).then_some((left_float, scale))
        }
        _ => None,
    }
}

fn aikoql_datatype(datatype: &str) -> Option<&'static str> {
    match datatype {
        "String" => Some("Text"),
        "Integer" => Some("Int"),
        "Float" => Some("Float"),
        "Boolean" => Some("Bool"),
        "Date" => Some("Date"),
        "Timestamp" => Some("DateTime"),
        "Json" => Some("Json"),
        _ => None,
    }
}

fn mapped(path: String, construct: &str, explanation: &str) -> LossEntry {
    LossEntry {
        path,
        construct: construct.into(),
        disposition: Disposition::Mapped,
        portable: true,
        reason_code: "OSSIE_IMPORT_MAPPED".into(),
        explanation: explanation.into(),
    }
}

fn dropped(path: String, construct: &str, code: &str, explanation: &str) -> LossEntry {
    LossEntry {
        path,
        construct: construct.into(),
        disposition: Disposition::Dropped,
        portable: false,
        reason_code: code.into(),
        explanation: explanation.into(),
    }
}

fn import_portable(
    parsed: &Preflight,
    bindings: &BTreeMap<String, String>,
    mut report: BoundedReport,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Import, ImportFailure> {
    let root = &parsed.document;
    let mut definition = OntologyDef {
        namespace: root["name"].as_str().expect("schema validated name").into(),
        version: "1".into(),
        ..OntologyDef::default()
    };
    report.push(mapped("/version".into(), "version", "pinned Ossie version"));
    report.push(mapped(
        "/name".into(),
        "model",
        "Ossie model name is the ontology namespace",
    ));
    if root.get("description").is_some() {
        report.push(dropped(
            "/description".into(),
            "description",
            "MODEL_DESCRIPTION_UNSUPPORTED",
            "AikoQL ontology has no model description field",
        ));
    }
    if let Some(context) = root.get("ai_context") {
        report_skipped_constructs(
            context,
            "/ai_context",
            "MODEL_AI_CONTEXT_UNSUPPORTED",
            "model AI context has no exact ontology mapping",
            &mut report,
        );
    }
    for (index, dataset) in root["datasets"]
        .as_array()
        .expect("schema validated datasets")
        .iter()
        .enumerate()
    {
        let name = dataset["name"]
            .as_str()
            .expect("schema validated dataset name");
        let Some(source) = dataset["source"].as_str() else {
            report.push(binding_loss(
                index,
                "SOURCE_EXPRESSION_UNSUPPORTED",
                "only a direct string source maps to a physical type",
            ));
            report_skipped_constructs(
                dataset,
                &format!("/datasets/{index}"),
                "DATASET_SOURCE_UNSUPPORTED",
                "dataset has no supported direct physical source",
                &mut report,
            );
            continue;
        };
        let mut class = ClassDef {
            name: name.into(),
            description: dataset["description"].as_str().map(str::to_owned),
            ..ClassDef::default()
        };
        let mut mapping = MappingEntry {
            source: bindings.get(name).cloned().unwrap_or_default(),
            physical_type: source.into(),
            class: name.into(),
            ..MappingEntry::default()
        };
        let mut field_to_physical = BTreeMap::new();
        let mut seen_fields = BTreeSet::new();
        let mut seen_physical = BTreeSet::new();
        for (field_index, field) in dataset["fields"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let field_name = field["name"].as_str().expect("schema validated field name");
            if !seen_fields.insert(field_name) {
                return Err(reject(
                    parsed,
                    invalid("INTERCHANGE_DUPLICATE_NAME", "field names must be unique"),
                ));
            }
            let path = format!("/datasets/{index}/fields/{field_index}");
            let Some(physical) = direct_identifier(&field["expression"]) else {
                report.push(dropped(
                    path.clone(),
                    "field",
                    "FIELD_EXPRESSION_UNSUPPORTED",
                    "only a quoted direct column maps to an ontology field",
                ));
                report_skipped_children(
                    field,
                    &path,
                    "FIELD_EXPRESSION_UNSUPPORTED",
                    "field metadata was not converted because its expression is unsupported",
                    &mut report,
                );
                continue;
            };
            let Some(aikoql_type) = field["datatype"].as_str().and_then(aikoql_datatype) else {
                let (code, explanation) = if field.get("datatype").is_some() {
                    (
                        "DATATYPE_UNSUPPORTED",
                        "datatype has no exact AikoQL equivalent",
                    )
                } else {
                    ("FIELD_DATATYPE_UNKNOWN", "field has no declared datatype")
                };
                report.push(dropped(path.clone(), "field", code, explanation));
                report_skipped_children(
                    field,
                    &path,
                    code,
                    "field was not converted because its datatype is unsupported or absent",
                    &mut report,
                );
                continue;
            };
            if !seen_physical.insert(physical.clone()) {
                return Err(reject(
                    parsed,
                    invalid(
                        "INTERCHANGE_ALIAS_CONFLICT",
                        "physical column has multiple field aliases",
                    ),
                ));
            }
            let property = PropertyDef {
                name: field_name.into(),
                value_type: aikoql_type.into(),
                ..PropertyDef::default()
            };
            if let Some(previous) = definition.property_defs.get(field_name) {
                if previous != &property {
                    return Err(reject(
                        parsed,
                        invalid(
                            "INTERCHANGE_PROPERTY_TYPE_CONFLICT",
                            "datasets disagree on a shared property type",
                        ),
                    ));
                }
            } else {
                definition.property_defs.insert(field_name.into(), property);
            }
            if physical != field_name {
                mapping
                    .property_map
                    .insert(physical.clone(), field_name.into());
            }
            field_to_physical.insert(field_name, physical);
            class.properties.push(field_name.into());
            if let Some(dialects) = field["expression"].get("nonportable_dialects") {
                report_skipped_constructs(
                    dialects,
                    &format!("{path}/expression/nonportable_dialects"),
                    "EXPRESSION_DIALECT_UNSUPPORTED",
                    "dialect expression is not converted",
                    &mut report,
                );
            }
            for key in [
                "dimension",
                "ai_context",
                "extended_metadata",
                "label",
                "display_name",
                "description",
                "nonportable_extensions",
            ] {
                if let Some(value) = field.get(key) {
                    report_skipped_constructs(
                        value,
                        &format!("{path}/{key}"),
                        "FIELD_METADATA_UNSUPPORTED",
                        "field metadata has no exact mapping in this adapter",
                        &mut report,
                    );
                }
            }
            report.push(mapped(
                path,
                "field",
                "direct source column maps to an ontology property",
            ));
        }
        if let Some(keys) = dataset["primary_key"].as_array() {
            let mut exact = true;
            let mut identity = Vec::with_capacity(keys.len());
            for key in keys {
                let name = key.as_str().expect("schema validated key");
                if let Some(physical) = field_to_physical.get(name) {
                    identity.push(physical.clone());
                } else {
                    exact = false;
                }
            }
            if exact {
                mapping.identity = identity;
            }
            report.push(if exact {
                mapped(
                    format!("/datasets/{index}/primary_key"),
                    "identity",
                    "primary key maps to the ordered physical identity",
                )
            } else {
                dropped(
                    format!("/datasets/{index}/primary_key"),
                    "identity",
                    "IDENTITY_FIELD_MISSING",
                    "a primary key names a field that was not imported",
                )
            });
        }
        for key in [
            "unique_keys",
            "ai_context",
            "metrics",
            "nonportable_extensions",
        ] {
            if let Some(value) = dataset.get(key) {
                report_skipped_constructs(
                    value,
                    &format!("/datasets/{index}/{key}"),
                    "DATASET_METADATA_UNSUPPORTED",
                    "dataset metadata has no exact mapping in this adapter",
                    &mut report,
                );
            }
        }
        definition.classes.insert(name.into(), class);
        definition.mappings.push(mapping);
        report.push(mapped(
            format!("/datasets/{index}"),
            "dataset",
            "dataset maps to a class and physical mapping",
        ));
    }
    if let Some(relationships) = root.get("relationships").and_then(Value::as_array) {
        for (index, relationship) in relationships.iter().enumerate() {
            let path = format!("/relationships/{index}");
            let from = relationship["from"]
                .as_str()
                .expect("schema validated relationship from");
            let to = relationship["to"]
                .as_str()
                .expect("schema validated relationship to");
            let name = relationship["name"]
                .as_str()
                .expect("schema validated relationship name");
            let source_index = definition.mappings.iter().position(|m| m.class == from);
            let target_index = definition.mappings.iter().position(|m| m.class == to);
            let from_columns = relationship["from_columns"]
                .as_array()
                .expect("schema validated from columns");
            let to_columns = relationship["to_columns"]
                .as_array()
                .expect("schema validated to columns");
            if source_index.is_none()
                || target_index.is_none()
                || from_columns.len() != 1
                || to_columns.len() != 1
            {
                report.push(dropped(
                    path.clone(),
                    "relationship",
                    "RELATIONSHIP_JOIN_UNSUPPORTED",
                    "relationship requires two imported datasets and one join column per side",
                ));
                report_skipped_children(
                    relationship,
                    &path,
                    "RELATIONSHIP_JOIN_UNSUPPORTED",
                    "relationship metadata was not converted because its join is unsupported",
                    &mut report,
                );
                continue;
            }
            let source_index = source_index.expect("checked above");
            let target_index = target_index.expect("checked above");
            let from_field = from_columns[0]
                .as_str()
                .expect("schema validated from field");
            let to_field = to_columns[0].as_str().expect("schema validated to field");
            let source_class = &definition.classes[from];
            let target_class = &definition.classes[to];
            if !source_class
                .properties
                .iter()
                .any(|field| field == from_field)
                || !target_class
                    .properties
                    .iter()
                    .any(|field| field == to_field)
            {
                report.push(dropped(
                    path.clone(),
                    "relationship",
                    "RELATIONSHIP_FIELD_MISSING",
                    "join field must name an imported field on each dataset",
                ));
                report_skipped_children(
                    relationship,
                    &path,
                    "RELATIONSHIP_FIELD_MISSING",
                    "relationship metadata was not converted because its field is missing",
                    &mut report,
                );
                continue;
            }
            let physical = |mapping: &MappingEntry, canonical: &str| {
                mapping
                    .property_map
                    .iter()
                    .find_map(|(physical, name)| (name == canonical).then_some(physical.clone()))
                    .unwrap_or_else(|| canonical.to_owned())
            };
            let from_column = physical(&definition.mappings[source_index], from_field);
            let to_column = physical(&definition.mappings[target_index], to_field);
            let target = &definition.mappings[target_index];
            let link = LinkDef {
                name: name.into(),
                column: from_column,
                target_source: target.source.clone(),
                target_type: target.physical_type.clone(),
                target_column: to_column,
                ..LinkDef::default()
            };
            let cardinality = match relationship["cardinality"].as_str().unwrap_or("ManyToOne") {
                "ManyToOne" => Cardinality::ManyToOne,
                "OneToOne" => Cardinality::OneToOne,
                "OneToMany" => Cardinality::OneToMany,
                _ => unreachable!("schema validated cardinality"),
            };
            if definition
                .relationships
                .contains_key(&(name.into(), Some(from.into())))
            {
                return Err(reject(
                    parsed,
                    invalid(
                        "INTERCHANGE_DUPLICATE_NAME",
                        "relationship names must be unique within a domain",
                    ),
                ));
            }
            definition.relationships.insert(
                (name.into(), Some(from.into())),
                RelDef {
                    name: name.into(),
                    domain: Some(from.into()),
                    range: Some(to.into()),
                    cardinality: Some(cardinality),
                    ..RelDef::default()
                },
            );
            definition.mappings[source_index].links.push(link);
            report.push(mapped(
                path.clone(),
                "relationship",
                "one-column join maps to a physical link and semantic relationship",
            ));
            for key in ["ai_context", "nonportable_extensions"] {
                if let Some(value) = relationship.get(key) {
                    report_skipped_constructs(
                        value,
                        &format!("{path}/{key}"),
                        "RELATIONSHIP_METADATA_UNSUPPORTED",
                        "relationship metadata has no exact mapping",
                        &mut report,
                    );
                }
            }
        }
    }
    if let Some(metrics) = root.get("metrics").and_then(Value::as_array) {
        let mut names = BTreeSet::new();
        for (index, metric) in metrics.iter().enumerate() {
            let path = format!("/metrics/{index}");
            let name = metric["name"]
                .as_str()
                .expect("schema validated metric name");
            if !names.insert(name) {
                return Err(reject(
                    parsed,
                    invalid("INTERCHANGE_DUPLICATE_NAME", "metric names must be unique"),
                ));
            }
            let converted = metric["expression"]["sql"]
                .as_str()
                .and_then(simple_metric_expression);
            let Some((function, dataset, arg, fields, aggregation, on_empty)) = converted else {
                report.push(dropped(
                    path.clone(),
                    "metric",
                    "METRIC_EXPRESSION_UNSUPPORTED",
                    "only a closed aggregate over a qualified field is supported",
                ));
                report_skipped_children(
                    metric,
                    &path,
                    "METRIC_EXPRESSION_UNSUPPORTED",
                    "metric metadata was not converted because its expression is unsupported",
                    &mut report,
                );
                continue;
            };
            let Some(class) = definition.classes.get(&dataset) else {
                report.push(dropped(
                    path.clone(),
                    "metric",
                    "METRIC_FIELD_MISSING",
                    "metric names a dataset that was not imported",
                ));
                report_skipped_children(
                    metric,
                    &path,
                    "METRIC_FIELD_MISSING",
                    "metric metadata was not converted because its dataset is missing",
                    &mut report,
                );
                continue;
            };
            if fields.iter().any(|field| {
                !class.properties.contains(field) || !definition.property_defs.contains_key(field)
            }) {
                report.push(dropped(
                    path.clone(),
                    "metric",
                    "METRIC_FIELD_MISSING",
                    "metric field was not imported with a type",
                ));
                report_skipped_children(
                    metric,
                    &path,
                    "METRIC_FIELD_MISSING",
                    "metric metadata was not converted because its field is missing",
                    &mut report,
                );
                continue;
            }
            let arithmetic = matches!(arg, MetricExpr::Arith { .. });
            if (arithmetic && numeric_shape(&arg, &definition).is_none())
                || fields.iter().any(|field| {
                    let value_type = definition.property_defs[field].value_type.as_str();
                    (arithmetic || matches!(function, AggFunc::Sum | AggFunc::Avg))
                        && !matches!(value_type, "Int" | "Float")
                        || (matches!(function, AggFunc::Min | AggFunc::Max) && value_type == "Bool")
                })
            {
                report.push(dropped(
                    path.clone(),
                    "metric",
                    "METRIC_FIELD_TYPE_UNSUPPORTED",
                    "aggregate is incompatible with the field type",
                ));
                report_skipped_children(
                    metric,
                    &path,
                    "METRIC_FIELD_TYPE_UNSUPPORTED",
                    "metric metadata was not converted because its field type is unsupported",
                    &mut report,
                );
                continue;
            }
            definition.metrics.push(MetricDef {
                id: name.into(),
                name: name.into(),
                aliases: Vec::new(),
                description: metric["description"].as_str().map(str::to_owned),
                expression: MetricExpr::Agg {
                    func: function,
                    arg: Box::new(arg),
                    filter: None,
                },
                grain: vec![SemanticRef::Class(dataset)],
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
            report.push(mapped(
                path.clone(),
                "metric",
                "closed aggregate maps to a typed metric expression",
            ));
            if let Some(dialects) = metric["expression"].get("nonportable_dialects") {
                report_skipped_constructs(
                    dialects,
                    &format!("{path}/expression/nonportable_dialects"),
                    "EXPRESSION_DIALECT_UNSUPPORTED",
                    "dialect expression is not converted",
                    &mut report,
                );
            }
            for key in [
                "display_name",
                "datatype",
                "ai_context",
                "extended_metadata",
                "nonportable_extensions",
            ] {
                if let Some(value) = metric.get(key) {
                    report_skipped_constructs(
                        value,
                        &format!("{path}/{key}"),
                        "METRIC_METADATA_UNSUPPORTED",
                        "metric metadata has no exact mapping",
                        &mut report,
                    );
                }
            }
        }
    }
    for section in ["nonportable_extensions"] {
        if let Some(items) = root.get(section).and_then(Value::as_array) {
            for index in 0..items.len() {
                report.push(dropped(
                    format!("/{section}/{index}"),
                    section,
                    "SECTION_UNSUPPORTED",
                    "construct has no exact mapping in this adapter",
                ));
            }
        }
    }
    if report.overflow() {
        return Err(ImportFailure {
            error: Error {
                kind: ErrorKind::TooLarge,
                code: "INTERCHANGE_OUTPUT_TOO_LARGE",
                message: "conversion output exceeds byte limit",
            },
            report: Box::new(report.into()),
        });
    }
    report.sort();
    if let Err(error) = super::bounded_json(report.report()) {
        return Err(reject(parsed, error));
    }
    if let Err(error) = report.check(allow_approximation, allow_drop) {
        return Err(ImportFailure {
            error,
            report: Box::new(report.into()),
        });
    }
    definition.validate().map_err(|_| {
        reject(
            parsed,
            invalid(
                "INTERCHANGE_CANDIDATE_INVALID",
                "converted ontology is invalid",
            ),
        )
    })?;
    super::check_import_mapping_keys(&definition).map_err(|error| ImportFailure {
        error,
        report: Box::new(report.clone().into()),
    })?;
    Ok(Import {
        definition,
        report: report.into(),
    })
}

pub fn import(
    parsed: &Preflight,
    bindings: &BTreeMap<String, String>,
    allow_approximation: bool,
    allow_drop: bool,
) -> Result<Import, ImportFailure> {
    if parsed.format != Format::Ossie03 || parsed.version != "0.3.0.dev0" {
        return Err(reject(
            parsed,
            Error {
                kind: ErrorKind::UnsupportedVersion,
                code: "INTERCHANGE_VERSION_UNSUPPORTED",
                message: "Ossie version is unsupported",
            },
        ));
    }
    if !schema_valid(&parsed.document) {
        return Err(reject(
            parsed,
            invalid(
                "INTERCHANGE_SCHEMA_INVALID",
                "document fails the pinned Ossie schema",
            ),
        ));
    }
    let mut report = report(parsed);
    let datasets = parsed.document["datasets"]
        .as_array()
        .expect("schema validated datasets");
    let mut seen = BTreeSet::new();
    for (index, dataset) in datasets.iter().enumerate() {
        let name = dataset["name"].as_str().expect("schema validated name");
        if !seen.insert(name) {
            return Err(reject(
                parsed,
                invalid("INTERCHANGE_DUPLICATE_NAME", "dataset names must be unique"),
            ));
        }
        if bindings.get(name).is_none_or(String::is_empty) {
            report.push(binding_loss(
                index,
                "SOURCE_BINDING_REQUIRED",
                "dataset requires an explicit source binding",
            ));
        }
    }

    // The extension path restores an exact AikoQL definition, but only when
    // re-exporting it yields precisely the portable document the caller sent.
    let extension = parsed.document["nonportable_extensions"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["vendor_name"] == "AIKOQL"));
    let Some(extension) = extension else {
        return import_portable(parsed, bindings, report, allow_approximation, allow_drop);
    };
    let properties = decode_map(&extension["data"]["aikoql_properties"], 0).ok_or_else(|| {
        reject(
            parsed,
            invalid(
                "INTERCHANGE_EXTENSION_INVALID",
                "AikoQL extension is malformed",
            ),
        )
    })?;
    super::check_stored_ontology_budget(&properties).map_err(|error| reject(parsed, error))?;
    let mut definition = OntologyDef::from_property_map(&properties).map_err(|_| {
        reject(
            parsed,
            invalid(
                "INTERCHANGE_EXTENSION_INVALID",
                "AikoQL extension is malformed",
            ),
        )
    })?;
    let projection = ossie::export(&properties, true, true).map_err(|failed| ImportFailure {
        error: failed.error,
        report: failed.report,
    })?;
    if without_extensions(&projection.document) != without_extensions(&parsed.document) {
        return Err(reject(
            parsed,
            invalid(
                "INTERCHANGE_EXTENSION_MISMATCH",
                "AikoQL extension does not match the portable document",
            ),
        ));
    }
    inventory_extensions(&parsed.document, &projection.document, "", &mut report);
    for (index, mapping) in definition.mappings.iter().enumerate() {
        let name = projection.document["datasets"][index]["name"].as_str();
        let bound = name.and_then(|name| bindings.get(name));
        if bound.is_some_and(|source| source != &mapping.source) {
            report.push(binding_loss(
                index,
                "SOURCE_BINDING_MISMATCH",
                "explicit source binding differs from the extension",
            ));
        }
    }
    // The extension is caller-supplied. Its status, evidence and certificate
    // strings cannot become reviewed or certified facts through an import.
    let mut changed_metrics = BTreeSet::new();
    for (index, metric) in definition.metrics.iter_mut().enumerate() {
        if metric.status != DefinitionStatus::Draft {
            changed_metrics.insert(index);
            report.push(dropped(
                format!("/metrics/{index}/status"),
                "status",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported metric status requires a local review",
            ));
            metric.status = DefinitionStatus::Draft;
        }
        if metric.certification.take().is_some() {
            changed_metrics.insert(index);
            report.push(dropped(
                format!("/metrics/{index}/certification"),
                "certification",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported certification is not a local certification",
            ));
        }
        if !metric.evidence_refs.is_empty() {
            changed_metrics.insert(index);
            report.push(dropped(
                format!("/metrics/{index}/evidence_refs"),
                "evidence",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported evidence references are not verified locally",
            ));
            metric.evidence_refs.clear();
        }
    }
    for (index, dimension) in definition.dimensions.iter_mut().enumerate() {
        if dimension.status != DefinitionStatus::Draft {
            report.push(dropped(
                format!("/dimensions/{index}/status"),
                "status",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported dimension status requires a local review",
            ));
            dimension.status = DefinitionStatus::Draft;
        }
        if !dimension.evidence_refs.is_empty() {
            report.push(dropped(
                format!("/dimensions/{index}/evidence_refs"),
                "evidence",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported evidence references are not verified locally",
            ));
            dimension.evidence_refs.clear();
        }
    }
    for (index, term) in definition.terms.iter_mut().enumerate() {
        if term.status != DefinitionStatus::Draft {
            report.push(dropped(
                format!("/terms/{index}/status"),
                "status",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported term status requires a local review",
            ));
            term.status = DefinitionStatus::Draft;
        }
        if !term.evidence_refs.is_empty() {
            report.push(dropped(
                format!("/terms/{index}/evidence_refs"),
                "evidence",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported evidence references are not verified locally",
            ));
            term.evidence_refs.clear();
        }
    }
    for (index, rule) in definition.rules.iter_mut().enumerate() {
        if rule.status != DefinitionStatus::Draft {
            report.push(dropped(
                format!("/rules/{index}/status"),
                "status",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported rule status requires a local review",
            ));
            rule.status = DefinitionStatus::Draft;
        }
    }
    for (index, constraint) in definition.constraints.iter_mut().enumerate() {
        if constraint.status != DefinitionStatus::Draft {
            report.push(dropped(
                format!("/constraints/{index}/status"),
                "status",
                "IMPORTED_GOVERNANCE_UNTRUSTED",
                "imported constraint status requires a local review",
            ));
            constraint.status = DefinitionStatus::Draft;
        }
    }
    for entry in projection.report.losses.into_iter().filter(|entry| {
        !changed_metrics
            .iter()
            .any(|index| entry.path == format!("/metrics/{index}/nonportable"))
    }) {
        report.push(entry);
    }
    report.push(LossEntry {
        path: "/nonportable_extensions/AIKOQL".into(),
        construct: "extension".into(),
        disposition: Disposition::Mapped,
        portable: false,
        reason_code: "AIKOQL_EXTENSION".into(),
        explanation: "verified extension preserves typed fields; imported governance claims are reported separately".into(),
    });
    if report.overflow() {
        return Err(ImportFailure {
            error: Error {
                kind: ErrorKind::TooLarge,
                code: "INTERCHANGE_OUTPUT_TOO_LARGE",
                message: "conversion output exceeds byte limit",
            },
            report: Box::new(report.into()),
        });
    }
    report.sort();
    if let Err(error) = super::bounded_json(report.report()) {
        return Err(reject(parsed, error));
    }
    if let Err(error) = report.check(allow_approximation, allow_drop) {
        return Err(ImportFailure {
            error,
            report: Box::new(report.into()),
        });
    }
    definition.validate().map_err(|_| {
        reject(
            parsed,
            invalid(
                "INTERCHANGE_CANDIDATE_INVALID",
                "converted ontology is invalid",
            ),
        )
    })?;
    super::check_import_mapping_keys(&definition).map_err(|error| ImportFailure {
        error,
        report: Box::new(report.clone().into()),
    })?;
    Ok(Import {
        definition,
        report: report.into(),
    })
}
