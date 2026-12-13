//! The ontology's semantic definitions beyond classes: terms, metrics, dimensions, business rules
//! and checkable constraints. Each is one top-level section of a stored ontology, a list of maps.

use crate::knowledge::metric::MetricExpr;

/// What a definition points at in the ontology.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SemanticRef {
    Class(String),
    Property {
        class: String,
        property: String,
    },
    Relationship {
        name: String,
        domain: Option<String>,
    },
    Metric(String),
    Dimension(String),
}

/// Where a definition stands in review. Publication rules for each state come with governance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DefinitionStatus {
    Discovered,
    #[default]
    Draft,
    ReviewRequired,
    Approved,
    Certified,
    Published,
    Deprecated,
}

/// Another name for a term, metric or dimension.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TermAlias {
    pub text: String,
    pub locale: Option<String>,
    pub preferred: bool,
    /// Where the alias came from (a source, a reviewer, a proposal).
    pub source: Option<String>,
}

/// A business word and what it means in the ontology.
#[derive(Clone, Debug, PartialEq)]
pub struct TermDef {
    pub id: String,
    pub label: String,
    pub aliases: Vec<TermAlias>,
    pub description: Option<String>,
    pub refers_to: SemanticRef,
    pub locale: Option<String>,
    pub domain: Option<String>,
    pub evidence_refs: Vec<String>,
    pub status: DefinitionStatus,
}

/// How a metric's values combine across its grain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Aggregation {
    /// Sums over every dimension.
    Additive,
    /// Sums over every dimension but these: dimension ids, or `time` for the metric's own time.
    /// Over time, each `entity` stands in each time bucket for the one row `period_value` picks.
    SemiAdditive {
        non_additive_over: Vec<String>,
        period_value: PeriodValue,
        /// The property naming what one balance is about (an account).
        entity: SemanticRef,
    },
    /// Never summed again (averages, distinct counts, ratios).
    NonAdditive,
    /// Computed from other metrics.
    Derived,
}

/// Which row stands for an entity in a time bucket of a semi-additive metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeriodValue {
    /// The latest row inside the bucket; an entity with none adds nothing to it.
    LastInPeriod,
    /// The latest row on or before the bucket's end (a closed entity needs an explicit zero row).
    CarryForward,
}

impl PeriodValue {
    pub fn as_str(&self) -> &'static str {
        match self {
            PeriodValue::LastInPeriod => "last_in_period",
            PeriodValue::CarryForward => "carry_forward",
        }
    }
}

/// What a metric returns when nothing contributes to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnEmpty {
    Null,
    Zero,
}

/// The time property a metric is bucketed by, and the time zone of its buckets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeSemantics {
    pub time: SemanticRef,
    pub timezone: String,
}

/// A measure over imported objects.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricDef {
    pub id: String,
    pub name: String,
    pub aliases: Vec<TermAlias>,
    pub description: Option<String>,
    pub expression: MetricExpr,
    /// What one value of the metric is about (a class, property or dimension).
    pub grain: Vec<SemanticRef>,
    /// Dimension ids it may be sliced by.
    pub dimensions: Vec<String>,
    /// Boolean expressions every counted row must satisfy.
    pub filters: Vec<MetricExpr>,
    pub unit: Option<String>,
    /// Required: an undeclared aggregation is ambiguous.
    pub aggregation: Option<Aggregation>,
    pub time: Option<TimeSemantics>,
    /// Required: an undeclared empty result is ambiguous.
    pub on_empty: Option<OnEmpty>,
    pub evidence_refs: Vec<String>,
    pub certification: Option<String>,
    pub status: DefinitionStatus,
}

/// One level of a dimension hierarchy, rolling up to `parent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DimensionLevel {
    pub name: String,
    pub property: SemanticRef,
    pub parent: Option<String>,
}

/// An attribute metrics are sliced by.
#[derive(Clone, Debug, PartialEq)]
pub struct DimensionDef {
    pub id: String,
    pub name: String,
    pub aliases: Vec<TermAlias>,
    pub description: Option<String>,
    pub property: SemanticRef,
    pub levels: Vec<DimensionLevel>,
    pub unit: Option<String>,
    pub evidence_refs: Vec<String>,
    pub status: DefinitionStatus,
}

/// A business rule: what the domain means, in words, with the constraints that enforce it.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleDef {
    pub id: String,
    pub name: String,
    pub statement: String,
    pub applies_to: SemanticRef,
    /// Ids of the constraints that check this rule.
    pub constraints: Vec<String>,
    pub status: DefinitionStatus,
}

/// The closed set of machine checks a constraint may make.
#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintCheck {
    /// The property holds one of these values.
    AllowedValues {
        property: SemanticRef,
        values: Vec<String>,
    },
    /// The property is present and not null.
    Required { property: SemanticRef },
    /// The numeric property lies in `[min, max]`; either bound may be open.
    Range {
        property: SemanticRef,
        min: Option<String>,
        max: Option<String>,
    },
    /// No two objects of the class share these properties' values.
    Unique {
        class: String,
        properties: Vec<String>,
    },
    /// An object has at most `max` targets through the relationship.
    MaxCardinality { relationship: SemanticRef, max: u32 },
    /// The class has at least one source mapping.
    RequiresMapping { class: String },
}

/// Whether a failed constraint refuses or warns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConstraintSeverity {
    #[default]
    Error,
    Warning,
}

/// A deterministic check over the ontology or its objects.
#[derive(Clone, Debug, PartialEq)]
pub struct ConstraintDef {
    pub id: String,
    pub check: ConstraintCheck,
    pub severity: ConstraintSeverity,
    pub status: DefinitionStatus,
}

// ---- stored form ------------------------------------------------------------------------------

use crate::knowledge::diagnostics::Diagnostic;
use crate::knowledge::kom::{KError, KResult, Value};
use crate::knowledge::metric::{decode_expr, ExprError};
use std::collections::BTreeMap;

type Map = BTreeMap<String, Value>;

/// A decoding failure inside one item. The text names keys and kinds, never a stored value.
enum Bad {
    Malformed(String),
    TooLarge,
}

impl From<ExprError> for Bad {
    fn from(e: ExprError) -> Self {
        match e {
            ExprError::Malformed(s) => Bad::Malformed(s),
            ExprError::TooLarge => Bad::TooLarge,
        }
    }
}

type R<T> = Result<T, Bad>;

fn bad<T>(msg: impl Into<String>) -> R<T> {
    Err(Bad::Malformed(msg.into()))
}

fn as_map(v: &Value) -> R<&Map> {
    match v {
        Value::Map(m) => Ok(m),
        _ => bad("an item is not a map"),
    }
}

fn only(m: &Map, known: &[&str]) -> R<()> {
    if m.keys().all(|k| known.contains(&k.as_str())) {
        Ok(())
    } else {
        bad("an item has an unknown key")
    }
}

fn opt_text(m: &Map, key: &str) -> R<Option<String>> {
    match m.get(key) {
        None => Ok(None),
        Some(Value::Text(s)) => Ok(Some(s.clone())),
        Some(_) => bad(format!("{key} is not text")),
    }
}

fn req_text(m: &Map, key: &str) -> R<String> {
    opt_text(m, key)?.ok_or_else(|| Bad::Malformed(format!("{key} is missing")))
}

fn list<'a>(m: &'a Map, key: &str) -> R<&'a [Value]> {
    match m.get(key) {
        None => Ok(&[]),
        Some(Value::List(l)) => Ok(l),
        Some(_) => bad(format!("{key} is not a list")),
    }
}

fn texts(m: &Map, key: &str) -> R<Vec<String>> {
    list(m, key)?
        .iter()
        .map(|v| match v {
            Value::Text(s) => Ok(s.clone()),
            _ => bad(format!("{key} holds something other than text")),
        })
        .collect()
}

fn req<'a>(m: &'a Map, key: &str) -> R<&'a Value> {
    m.get(key)
        .ok_or_else(|| Bad::Malformed(format!("{key} is missing")))
}

fn put(m: &mut Map, key: &str, v: Value) {
    m.insert(key.to_string(), v);
}

fn put_text(m: &mut Map, key: &str, s: &str) {
    put(m, key, Value::Text(s.to_string()));
}

fn put_opt(m: &mut Map, key: &str, s: &Option<String>) {
    if let Some(s) = s {
        put_text(m, key, s);
    }
}

fn put_texts(m: &mut Map, key: &str, l: &[String]) {
    if !l.is_empty() {
        put(
            m,
            key,
            Value::List(l.iter().cloned().map(Value::Text).collect()),
        );
    }
}

impl DefinitionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            DefinitionStatus::Discovered => "discovered",
            DefinitionStatus::Draft => "draft",
            DefinitionStatus::ReviewRequired => "review_required",
            DefinitionStatus::Approved => "approved",
            DefinitionStatus::Certified => "certified",
            DefinitionStatus::Published => "published",
            DefinitionStatus::Deprecated => "deprecated",
        }
    }
    fn decode(m: &Map) -> R<Self> {
        use DefinitionStatus::*;
        let s = req_text(m, "status")?;
        [
            Discovered,
            Draft,
            ReviewRequired,
            Approved,
            Certified,
            Published,
            Deprecated,
        ]
        .into_iter()
        .find(|x| x.as_str() == s)
        .ok_or_else(|| Bad::Malformed("status is not a known status".into()))
    }
}

impl SemanticRef {
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        match self {
            SemanticRef::Class(c) => {
                put_text(&mut m, "kind", "class");
                put_text(&mut m, "class", c);
            }
            SemanticRef::Property { class, property } => {
                put_text(&mut m, "kind", "property");
                put_text(&mut m, "class", class);
                put_text(&mut m, "property", property);
            }
            SemanticRef::Relationship { name, domain } => {
                put_text(&mut m, "kind", "relationship");
                put_text(&mut m, "name", name);
                put_opt(&mut m, "domain", domain);
            }
            SemanticRef::Metric(id) => {
                put_text(&mut m, "kind", "metric");
                put_text(&mut m, "id", id);
            }
            SemanticRef::Dimension(id) => {
                put_text(&mut m, "kind", "dimension");
                put_text(&mut m, "id", id);
            }
        }
        Value::Map(m)
    }

    /// Reads a reference written as `to_value` writes it; the error names keys, never values.
    pub fn from_value(v: &Value) -> KResult<Self> {
        Self::decode(v).map_err(|b| {
            KError::InvalidObject(match b {
                Bad::Malformed(why) => format!("refers_to: {why}"),
                Bad::TooLarge => "refers_to is too large".into(),
            })
        })
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        Ok(match req_text(m, "kind")?.as_str() {
            "class" => {
                only(m, &["kind", "class"])?;
                SemanticRef::Class(req_text(m, "class")?)
            }
            "property" => {
                only(m, &["kind", "class", "property"])?;
                SemanticRef::Property {
                    class: req_text(m, "class")?,
                    property: req_text(m, "property")?,
                }
            }
            "relationship" => {
                only(m, &["kind", "name", "domain"])?;
                SemanticRef::Relationship {
                    name: req_text(m, "name")?,
                    domain: opt_text(m, "domain")?,
                }
            }
            "metric" => {
                only(m, &["kind", "id"])?;
                SemanticRef::Metric(req_text(m, "id")?)
            }
            "dimension" => {
                only(m, &["kind", "id"])?;
                SemanticRef::Dimension(req_text(m, "id")?)
            }
            _ => return bad("a reference has an unknown kind"),
        })
    }
}

fn refs(m: &Map, key: &str) -> R<Vec<SemanticRef>> {
    list(m, key)?.iter().map(SemanticRef::decode).collect()
}

fn put_refs(m: &mut Map, key: &str, l: &[SemanticRef]) {
    if !l.is_empty() {
        put(
            m,
            key,
            Value::List(l.iter().map(SemanticRef::to_value).collect()),
        );
    }
}

fn aliases(m: &Map) -> R<Vec<TermAlias>> {
    list(m, "aliases")?
        .iter()
        .map(|v| {
            let a = as_map(v)?;
            only(a, &["text", "locale", "preferred", "source"])?;
            let preferred = match a.get("preferred") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return bad("preferred is not a boolean"),
            };
            Ok(TermAlias {
                text: req_text(a, "text")?,
                locale: opt_text(a, "locale")?,
                preferred,
                source: opt_text(a, "source")?,
            })
        })
        .collect()
}

fn put_aliases(m: &mut Map, l: &[TermAlias]) {
    if l.is_empty() {
        return;
    }
    let items = l
        .iter()
        .map(|a| {
            let mut am = Map::new();
            put_text(&mut am, "text", &a.text);
            put_opt(&mut am, "locale", &a.locale);
            if a.preferred {
                put(&mut am, "preferred", Value::Bool(true));
            }
            put_opt(&mut am, "source", &a.source);
            Value::Map(am)
        })
        .collect();
    put(m, "aliases", Value::List(items));
}

impl TermDef {
    const KEYS: &'static [&'static str] = &[
        "id",
        "label",
        "aliases",
        "description",
        "refers_to",
        "locale",
        "domain",
        "evidence_refs",
        "status",
    ];

    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        put_text(&mut m, "id", &self.id);
        put_text(&mut m, "label", &self.label);
        put_aliases(&mut m, &self.aliases);
        put_opt(&mut m, "description", &self.description);
        put(&mut m, "refers_to", self.refers_to.to_value());
        put_opt(&mut m, "locale", &self.locale);
        put_opt(&mut m, "domain", &self.domain);
        put_texts(&mut m, "evidence_refs", &self.evidence_refs);
        put_text(&mut m, "status", self.status.as_str());
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        only(m, Self::KEYS)?;
        Ok(TermDef {
            id: req_text(m, "id")?,
            label: req_text(m, "label")?,
            aliases: aliases(m)?,
            description: opt_text(m, "description")?,
            refers_to: SemanticRef::decode(req(m, "refers_to")?)?,
            locale: opt_text(m, "locale")?,
            domain: opt_text(m, "domain")?,
            evidence_refs: texts(m, "evidence_refs")?,
            status: DefinitionStatus::decode(m)?,
        })
    }
}

impl Aggregation {
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        let class = match self {
            Aggregation::Additive => "additive",
            Aggregation::SemiAdditive {
                non_additive_over,
                period_value,
                entity,
            } => {
                put_texts(&mut m, "non_additive_over", non_additive_over);
                put_text(&mut m, "period_value", period_value.as_str());
                put(&mut m, "entity", entity.to_value());
                "semi_additive"
            }
            Aggregation::NonAdditive => "non_additive",
            Aggregation::Derived => "derived",
        };
        put_text(&mut m, "class", class);
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        Ok(match req_text(m, "class")?.as_str() {
            "semi_additive" => {
                only(m, &["class", "non_additive_over", "period_value", "entity"])?;
                let over = texts(m, "non_additive_over")?;
                if over.is_empty() {
                    return bad("a semi-additive metric names no dimension it cannot sum over");
                }
                let period_value = match req_text(m, "period_value")?.as_str() {
                    "last_in_period" => PeriodValue::LastInPeriod,
                    "carry_forward" => PeriodValue::CarryForward,
                    _ => return bad("period_value is not last_in_period or carry_forward"),
                };
                Aggregation::SemiAdditive {
                    non_additive_over: over,
                    period_value,
                    entity: SemanticRef::decode(req(m, "entity")?)?,
                }
            }
            c => {
                only(m, &["class"])?;
                match c {
                    "additive" => Aggregation::Additive,
                    "non_additive" => Aggregation::NonAdditive,
                    "derived" => Aggregation::Derived,
                    _ => return bad("aggregation has an unknown class"),
                }
            }
        })
    }
}

fn expr(v: &Value) -> R<MetricExpr> {
    Ok(decode_expr(v)?)
}

impl MetricDef {
    const KEYS: &'static [&'static str] = &[
        "id",
        "name",
        "aliases",
        "description",
        "expression",
        "grain",
        "dimensions",
        "filters",
        "unit",
        "aggregation",
        "time",
        "on_empty",
        "evidence_refs",
        "certification",
        "status",
    ];

    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        put_text(&mut m, "id", &self.id);
        put_text(&mut m, "name", &self.name);
        put_aliases(&mut m, &self.aliases);
        put_opt(&mut m, "description", &self.description);
        put(&mut m, "expression", self.expression.to_value());
        put_refs(&mut m, "grain", &self.grain);
        put_texts(&mut m, "dimensions", &self.dimensions);
        if !self.filters.is_empty() {
            put(
                &mut m,
                "filters",
                Value::List(self.filters.iter().map(MetricExpr::to_value).collect()),
            );
        }
        put_opt(&mut m, "unit", &self.unit);
        if let Some(a) = &self.aggregation {
            put(&mut m, "aggregation", a.to_value());
        }
        if let Some(t) = &self.time {
            let mut tm = Map::new();
            put(&mut tm, "property", t.time.to_value());
            put_text(&mut tm, "timezone", &t.timezone);
            put(&mut m, "time", Value::Map(tm));
        }
        if let Some(e) = self.on_empty {
            let s = match e {
                OnEmpty::Null => "null",
                OnEmpty::Zero => "zero",
            };
            put_text(&mut m, "on_empty", s);
        }
        put_texts(&mut m, "evidence_refs", &self.evidence_refs);
        put_opt(&mut m, "certification", &self.certification);
        put_text(&mut m, "status", self.status.as_str());
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        only(m, Self::KEYS)?;
        let time = match m.get("time") {
            None => None,
            Some(t) => {
                let tm = as_map(t)?;
                only(tm, &["property", "timezone"])?;
                Some(TimeSemantics {
                    time: SemanticRef::decode(req(tm, "property")?)?,
                    timezone: req_text(tm, "timezone")?,
                })
            }
        };
        let on_empty = match opt_text(m, "on_empty")?.as_deref() {
            None => None,
            Some("null") => Some(OnEmpty::Null),
            Some("zero") => Some(OnEmpty::Zero),
            Some(_) => return bad("on_empty is neither null nor zero"),
        };
        Ok(MetricDef {
            id: req_text(m, "id")?,
            name: req_text(m, "name")?,
            aliases: aliases(m)?,
            description: opt_text(m, "description")?,
            expression: expr(req(m, "expression")?)?,
            grain: refs(m, "grain")?,
            dimensions: texts(m, "dimensions")?,
            filters: list(m, "filters")?.iter().map(expr).collect::<R<_>>()?,
            unit: opt_text(m, "unit")?,
            aggregation: m.get("aggregation").map(Aggregation::decode).transpose()?,
            time,
            on_empty,
            evidence_refs: texts(m, "evidence_refs")?,
            certification: opt_text(m, "certification")?,
            status: DefinitionStatus::decode(m)?,
        })
    }
}

impl DimensionDef {
    const KEYS: &'static [&'static str] = &[
        "id",
        "name",
        "aliases",
        "description",
        "property",
        "levels",
        "unit",
        "evidence_refs",
        "status",
    ];

    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        put_text(&mut m, "id", &self.id);
        put_text(&mut m, "name", &self.name);
        put_aliases(&mut m, &self.aliases);
        put_opt(&mut m, "description", &self.description);
        put(&mut m, "property", self.property.to_value());
        if !self.levels.is_empty() {
            let levels = self
                .levels
                .iter()
                .map(|l| {
                    let mut lm = Map::new();
                    put_text(&mut lm, "name", &l.name);
                    put(&mut lm, "property", l.property.to_value());
                    put_opt(&mut lm, "parent", &l.parent);
                    Value::Map(lm)
                })
                .collect();
            put(&mut m, "levels", Value::List(levels));
        }
        put_opt(&mut m, "unit", &self.unit);
        put_texts(&mut m, "evidence_refs", &self.evidence_refs);
        put_text(&mut m, "status", self.status.as_str());
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        only(m, Self::KEYS)?;
        let levels = list(m, "levels")?
            .iter()
            .map(|l| {
                let lm = as_map(l)?;
                only(lm, &["name", "property", "parent"])?;
                Ok(DimensionLevel {
                    name: req_text(lm, "name")?,
                    property: SemanticRef::decode(req(lm, "property")?)?,
                    parent: opt_text(lm, "parent")?,
                })
            })
            .collect::<R<_>>()?;
        Ok(DimensionDef {
            id: req_text(m, "id")?,
            name: req_text(m, "name")?,
            aliases: aliases(m)?,
            description: opt_text(m, "description")?,
            property: SemanticRef::decode(req(m, "property")?)?,
            levels,
            unit: opt_text(m, "unit")?,
            evidence_refs: texts(m, "evidence_refs")?,
            status: DefinitionStatus::decode(m)?,
        })
    }
}

impl RuleDef {
    const KEYS: &'static [&'static str] = &[
        "id",
        "name",
        "statement",
        "applies_to",
        "constraints",
        "status",
    ];

    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        put_text(&mut m, "id", &self.id);
        put_text(&mut m, "name", &self.name);
        put_text(&mut m, "statement", &self.statement);
        put(&mut m, "applies_to", self.applies_to.to_value());
        put_texts(&mut m, "constraints", &self.constraints);
        put_text(&mut m, "status", self.status.as_str());
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        only(m, Self::KEYS)?;
        Ok(RuleDef {
            id: req_text(m, "id")?,
            name: req_text(m, "name")?,
            statement: req_text(m, "statement")?,
            applies_to: SemanticRef::decode(req(m, "applies_to")?)?,
            constraints: texts(m, "constraints")?,
            status: DefinitionStatus::decode(m)?,
        })
    }
}

impl ConstraintCheck {
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        let kind = match self {
            ConstraintCheck::AllowedValues { property, values } => {
                put(&mut m, "property", property.to_value());
                put_texts(&mut m, "values", values);
                "allowed_values"
            }
            ConstraintCheck::Required { property } => {
                put(&mut m, "property", property.to_value());
                "required"
            }
            ConstraintCheck::Range { property, min, max } => {
                put(&mut m, "property", property.to_value());
                put_opt(&mut m, "min", min);
                put_opt(&mut m, "max", max);
                "range"
            }
            ConstraintCheck::Unique { class, properties } => {
                put_text(&mut m, "class", class);
                put_texts(&mut m, "properties", properties);
                "unique"
            }
            ConstraintCheck::MaxCardinality { relationship, max } => {
                put(&mut m, "relationship", relationship.to_value());
                put(&mut m, "max", Value::Int(i64::from(*max)));
                "max_cardinality"
            }
            ConstraintCheck::RequiresMapping { class } => {
                put_text(&mut m, "class", class);
                "requires_mapping"
            }
        };
        put_text(&mut m, "kind", kind);
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        let property = || SemanticRef::decode(req(m, "property")?);
        Ok(match req_text(m, "kind")?.as_str() {
            "allowed_values" => {
                only(m, &["kind", "property", "values"])?;
                ConstraintCheck::AllowedValues {
                    property: property()?,
                    values: texts(m, "values")?,
                }
            }
            "required" => {
                only(m, &["kind", "property"])?;
                ConstraintCheck::Required {
                    property: property()?,
                }
            }
            "range" => {
                only(m, &["kind", "property", "min", "max"])?;
                let bound = |k: &str| -> R<Option<String>> {
                    match opt_text(m, k)? {
                        Some(s) if !crate::knowledge::metric::is_decimal(&s) => {
                            bad(format!("{k} is not a decimal number"))
                        }
                        b => Ok(b),
                    }
                };
                ConstraintCheck::Range {
                    property: property()?,
                    min: bound("min")?,
                    max: bound("max")?,
                }
            }
            "unique" => {
                only(m, &["kind", "class", "properties"])?;
                ConstraintCheck::Unique {
                    class: req_text(m, "class")?,
                    properties: texts(m, "properties")?,
                }
            }
            "max_cardinality" => {
                only(m, &["kind", "relationship", "max"])?;
                let max = match req(m, "max")? {
                    Value::Int(n) => u32::try_from(*n)
                        .map_err(|_| Bad::Malformed("max is out of range".into()))?,
                    _ => return bad("max is not an integer"),
                };
                ConstraintCheck::MaxCardinality {
                    relationship: SemanticRef::decode(req(m, "relationship")?)?,
                    max,
                }
            }
            "requires_mapping" => {
                only(m, &["kind", "class"])?;
                ConstraintCheck::RequiresMapping {
                    class: req_text(m, "class")?,
                }
            }
            _ => return bad("a check has an unknown kind"),
        })
    }
}

impl ConstraintDef {
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        put_text(&mut m, "id", &self.id);
        put(&mut m, "check", self.check.to_value());
        let sev = match self.severity {
            ConstraintSeverity::Error => "error",
            ConstraintSeverity::Warning => "warning",
        };
        put_text(&mut m, "severity", sev);
        put_text(&mut m, "status", self.status.as_str());
        Value::Map(m)
    }

    fn decode(v: &Value) -> R<Self> {
        let m = as_map(v)?;
        only(m, &["id", "check", "severity", "status"])?;
        let severity = match req_text(m, "severity")?.as_str() {
            "error" => ConstraintSeverity::Error,
            "warning" => ConstraintSeverity::Warning,
            _ => return bad("severity is neither error nor warning"),
        };
        Ok(ConstraintDef {
            id: req_text(m, "id")?,
            check: ConstraintCheck::decode(req(m, "check")?)?,
            severity,
            status: DefinitionStatus::decode(m)?,
        })
    }
}

/// The decoded items of one section, or the diagnostic naming the first bad item.
fn section<T>(props: &Map, key: &'static str, one: fn(&Value) -> R<T>) -> KResult<Vec<T>> {
    let refuse = |code: &str, i: Option<usize>, detail: &str| {
        let d = Diagnostic::new(code, None, key).expect("a code and section in the table");
        let d = match i {
            Some(i) => d.at(i),
            None => d,
        };
        KError::InvalidObject(format!("{d} ({detail})"))
    };
    let items = match props.get(key) {
        None => return Ok(Vec::new()),
        Some(Value::List(l)) => l,
        Some(_) => return Err(refuse("ONT-STRUCT-003", None, "the section is not a list")),
    };
    items
        .iter()
        .enumerate()
        .map(|(i, v)| match one(v) {
            Ok(t) => Ok(t),
            Err(Bad::Malformed(d)) => Err(refuse("ONT-STRUCT-003", Some(i), &d)),
            Err(Bad::TooLarge) => Err(refuse("ONT-STRUCT-004", Some(i), "expression too large")),
        })
        .collect()
}

/// The decoded sections of a stored ontology.
pub(crate) struct Sections {
    pub terms: Vec<TermDef>,
    pub metrics: Vec<MetricDef>,
    pub dimensions: Vec<DimensionDef>,
    pub rules: Vec<RuleDef>,
    pub constraints: Vec<ConstraintDef>,
}

pub(crate) fn decode_sections(props: &Map) -> KResult<Sections> {
    Ok(Sections {
        terms: section(props, "terms", TermDef::decode)?,
        metrics: section(props, "metrics", MetricDef::decode)?,
        dimensions: section(props, "dimensions", DimensionDef::decode)?,
        rules: section(props, "rules", RuleDef::decode)?,
        constraints: section(props, "constraints", ConstraintDef::decode)?,
    })
}

/// Write each non-empty section into `m`.
pub(crate) fn encode_sections(
    m: &mut Map,
    terms: &[TermDef],
    metrics: &[MetricDef],
    dimensions: &[DimensionDef],
    rules: &[RuleDef],
    constraints: &[ConstraintDef],
) {
    let mut one = |key: &str, items: Vec<Value>| {
        if !items.is_empty() {
            m.insert(key.to_string(), Value::List(items));
        }
    };
    one("terms", terms.iter().map(TermDef::to_value).collect());
    one("metrics", metrics.iter().map(MetricDef::to_value).collect());
    one(
        "dimensions",
        dimensions.iter().map(DimensionDef::to_value).collect(),
    );
    one("rules", rules.iter().map(RuleDef::to_value).collect());
    one(
        "constraints",
        constraints.iter().map(ConstraintDef::to_value).collect(),
    );
}
