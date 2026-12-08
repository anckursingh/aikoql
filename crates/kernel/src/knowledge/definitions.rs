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
    /// Sums over every dimension but these (usually time).
    SemiAdditive { non_additive_over: Vec<String> },
    /// Never summed again (averages, distinct counts, ratios).
    NonAdditive,
    /// Computed from other metrics.
    Derived,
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
