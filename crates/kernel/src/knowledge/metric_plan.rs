//! PR 11 C2: a structured metric question, planned against an ontology version.
//!
//! The planner is pure: an ontology and a question give a [`MetricPlan`] (what to read, along
//! which joins, grouped how) or every answerability [`Finding`] that applies. Joins follow
//! mapping links, which are N:1 by construction (an import draws an edge only to the one row
//! whose key matches), and only when the link's relationship is declared from the source class
//! to the target class. A path that would fan out (1:N) or that has several routes is refused,
//! never picked.

use crate::knowledge::metric::Literal;
use crate::knowledge::ontology::OntologyDef;
use std::collections::{BTreeMap, BTreeSet};

/// A metric question: no query text, only names the ontology defines.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Question {
    /// A metric id or alias.
    pub metric: String,
    /// Dimension ids to group by.
    pub group_by: Vec<String>,
    pub filters: Vec<QuestionFilter>,
    pub time: Option<TimeWindow>,
}

/// `dimension op value`, applied to the rows before they are aggregated.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionFilter {
    pub dimension: String,
    pub op: FilterOp,
    pub value: Literal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilterOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A half-open time range `[from, to)` over the metric's time, and an optional grain. A
/// `YYYY-MM-DD` bound is a local date in the metric's zone; RFC 3339 is an instant.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimeWindow {
    pub from: Option<String>,
    pub to: Option<String>,
    pub grain: Option<String>,
}

/// Why a question cannot be answered. A refusal lists every category that applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    ConceptAbsent,
    Unmapped,
    MetricUndefined,
    RelationshipMissing,
    SourceInaccessible,
    TimeRangeUnsupported,
    Ambiguous,
    EvidenceInsufficient,
}

impl Category {
    pub fn as_str(&self) -> &'static str {
        match self {
            Category::ConceptAbsent => "concept_absent",
            Category::Unmapped => "unmapped",
            Category::MetricUndefined => "metric_undefined",
            Category::RelationshipMissing => "relationship_missing",
            Category::SourceInaccessible => "source_inaccessible",
            Category::TimeRangeUnsupported => "time_range_unsupported",
            Category::Ambiguous => "ambiguous",
            Category::EvidenceInsufficient => "evidence_insufficient",
        }
    }
}

/// One reason a question cannot be answered, in words that name only ontology terms.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub category: Category,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanError {
    /// The question itself is malformed (not an answerability category).
    Invalid(String),
    /// Every finding that applies, sorted.
    Unanswerable(Vec<Finding>),
}

/// What one metric question reads and how it groups.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricPlan {
    /// The metric's id (an alias is resolved).
    pub metric: String,
    /// SHA-256 of the metric definition's canonical encoding.
    pub digest: String,
    pub group_by: Vec<GroupKey>,
    pub filters: Vec<PlannedFilter>,
    pub time: Option<TimeWindow>,
    pub body: PlanBody,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanBody {
    /// Rows of one grain class, joined along N:1 links.
    Base(BasePlan),
    /// A metric over other metrics: each part is planned against the same question and the
    /// parts are combined per group.
    Derived(Vec<MetricPlan>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct BasePlan {
    /// The class one row of the metric is about.
    pub grain: String,
    /// The joins from the grain, each class reached once, in the order to follow them.
    pub joins: Vec<Join>,
    /// Containers (physical types) holding each class's rows.
    pub containers: BTreeMap<String, Vec<String>>,
    /// Properties read, by class.
    pub reads: BTreeMap<String, BTreeSet<String>>,
}

/// Follow `relationship` from a row of `from` to the one row of `to` it names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Join {
    pub from: String,
    pub relationship: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GroupKey {
    pub dimension: String,
    pub class: String,
    pub property: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedFilter {
    pub dimension: String,
    pub class: String,
    pub property: String,
    pub op: FilterOp,
    pub value: Literal,
}

/// Plan `q` against `def`.
pub fn plan(def: &OntologyDef, q: &Question) -> Result<MetricPlan, PlanError> {
    let _ = (def, q);
    Err(PlanError::Invalid("not planned yet".into()))
}
