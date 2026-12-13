//! PR 11 C2: a structured metric question, planned against an ontology version.
//!
//! The planner is pure: an ontology and a question give a [`MetricPlan`] (what to read, along
//! which joins, grouped how) or every answerability [`Finding`] that applies. Joins follow
//! mapping links, which are N:1 by construction (an import draws an edge only to the one row
//! whose key matches), and only when the link's relationship is declared from the source class
//! to the target class. A path that would fan out (1:N) or that has several routes is refused,
//! never picked.

use crate::knowledge::definitions::{
    Aggregation, DefinitionStatus, MetricDef, SemanticRef, TimeSemantics,
};
use crate::knowledge::diagnostics::Severity;
use crate::knowledge::governance::policy_digest;
use crate::knowledge::metric::{Literal, MetricExpr};
use crate::knowledge::metric_check::TIME_GRAINS;
use crate::knowledge::metric_eval::{bucket_start, parse_date, parse_timestamp};
use crate::knowledge::ontology::{Cardinality, MappingEntry, OntologyDef};
use crate::knowledge::validate::nodes;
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
    /// The question this plan answers. `run` plans it again and runs only an equal plan, so
    /// a plan edited after planning never runs under the metric's name.
    pub question: Question,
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
    /// Rate tables `convert_currency` reads, by class, with the rate properties read.
    pub rates: BTreeMap<String, BTreeSet<String>>,
    /// For each container read (rate tables too): canonical property → stored column.
    pub columns: BTreeMap<String, BTreeMap<String, String>>,
    /// Stored columns a join matches on, by container: joining on a column names it.
    pub link_columns: BTreeMap<String, BTreeSet<String>>,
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

/// What a rate table gives `convert_currency`, when its class lists the property.
const RATE_PROPERTIES: [&str; 6] = [
    "from_currency",
    "to_currency",
    "rate",
    "effective_from",
    "effective_to",
    "rate_type",
];

/// The most routes counted from the grain to one class; past it the question is ambiguous.
pub const MAX_ROUTES: usize = 64;
/// The most steps one route search takes, dead ends included.
const MAX_STEPS: usize = MAX_ROUTES * 64;

/// Plan `q` against `def`: the plan, or every finding that applies.
pub fn plan(def: &OntologyDef, q: &Question) -> Result<MetricPlan, PlanError> {
    check_question(q)?;
    let metric = match resolve(def, &q.metric) {
        Ok(m) => m,
        Err(f) => {
            // every category that applies: the dimensions are still looked up
            let mut findings = BTreeSet::from([f]);
            let named = q
                .group_by
                .iter()
                .enumerate()
                .map(|(i, g)| (format!("group_by[{i}]"), g));
            let filtered = q.filters.iter().enumerate();
            let filtered = filtered.map(|(i, f)| (format!("filters[{i}]"), &f.dimension));
            for (what, id) in named.chain(filtered) {
                if !def.dimensions.iter().any(|d| &d.id == id) {
                    findings.insert(finding(
                        Category::ConceptAbsent,
                        format!("{what} names no dimension the ontology defines"),
                    ));
                }
            }
            return Err(PlanError::Unanswerable(findings.into_iter().collect()));
        }
    };
    // a metric nested or expanded past the bounds, or on a cycle, is refused before any part is
    // planned: the plan's recursion is as deep as the nesting and as wide as the expansion
    let at = def.metrics.iter().position(|m| std::ptr::eq(m, metric));
    let shape = at.and_then(|i| crate::knowledge::metric_check::derived_shape(&def.metrics)[i]);
    if shape.is_none() || crate::knowledge::metric_check::too_big(shape) {
        return Err(PlanError::Unanswerable(vec![finding(
            Category::MetricUndefined,
            format!("metric '{}' fails its ontology checks", metric.id),
        )]));
    }
    let failing = failing_metrics(def);
    let mut findings = BTreeSet::new();
    let p = plan_metric(def, metric, q, &failing, &mut findings);
    match p {
        Some(p) if findings.is_empty() => Ok(p),
        _ => Err(PlanError::Unanswerable(findings.into_iter().collect())),
    }
}

fn invalid(m: impl Into<String>) -> PlanError {
    PlanError::Invalid(m.into())
}

/// The question's own shape: never an answerability category.
/// The most dimensions one question may group by. Every listed name is looked up and an unknown
/// one is a finding, so a question's lists are bounded before any lookup: the reply stays small
/// whatever is sent.
pub const MAX_GROUP_BY: usize = 32;
/// The most filters one question may carry (each is a comparison on every row read).
pub const MAX_FILTERS: usize = 64;

fn check_question(q: &Question) -> Result<(), PlanError> {
    if q.metric.trim().is_empty() {
        return Err(invalid("the question names no metric"));
    }
    if q.group_by.len() > MAX_GROUP_BY {
        return Err(invalid(format!(
            "group_by lists at most {MAX_GROUP_BY} dimensions"
        )));
    }
    if q.filters.len() > MAX_FILTERS {
        return Err(invalid(format!(
            "filters lists at most {MAX_FILTERS} filters"
        )));
    }
    let mut seen = BTreeSet::new();
    if let Some(i) = q.group_by.iter().position(|g| !seen.insert(g)) {
        return Err(invalid(format!("group_by[{i}] repeats a dimension")));
    }
    let Some(t) = &q.time else { return Ok(()) };
    if let Some(g) = &t.grain {
        if !TIME_GRAINS.contains(&g.as_str()) {
            return Err(invalid(format!(
                "time.grain is not one of {}",
                TIME_GRAINS.join(", ")
            )));
        }
    }
    let bound = |b: &Option<String>, name: &str| -> Result<Option<(bool, i64)>, PlanError> {
        match b {
            None => Ok(None),
            Some(s) => parse_date(s)
                .map(|d| (true, d))
                .or_else(|| parse_timestamp(s).map(|i| (false, i.secs)))
                .map(Some)
                .ok_or_else(|| invalid(format!("time.{name} is not YYYY-MM-DD or RFC 3339"))),
        }
    };
    if let (Some((fd, f)), Some((td, t))) = (bound(&t.from, "from")?, bound(&t.to, "to")?) {
        if fd != td {
            return Err(invalid(
                "time.from and time.to are not both dates or both instants",
            ));
        }
        if f >= t {
            return Err(invalid("time.from is not before time.to"));
        }
    }
    Ok(())
}

/// A metric by id, else by alias; the question's text is never echoed.
fn resolve<'d>(def: &'d OntologyDef, name: &str) -> Result<&'d MetricDef, Finding> {
    if let Some(m) = def.metrics.iter().find(|m| m.id == name) {
        return Ok(m);
    }
    let named: Vec<&MetricDef> = def
        .metrics
        .iter()
        .filter(|m| m.aliases.iter().any(|a| a.text == name))
        .collect();
    match named.as_slice() {
        [one] => Ok(one),
        [] => Err(finding(
            Category::ConceptAbsent,
            "the ontology defines no metric by that name",
        )),
        many => {
            let mut ids: Vec<&str> = many.iter().map(|m| m.id.as_str()).collect();
            ids.sort_unstable();
            Err(finding(
                Category::Ambiguous,
                format!(
                    "the name is an alias of several metrics: {}",
                    ids.join(", ")
                ),
            ))
        }
    }
}

fn finding(category: Category, message: impl Into<String>) -> Finding {
    Finding {
        category,
        message: message.into(),
    }
}

/// Ids of metrics with an error from any ontology check.
fn failing_metrics(def: &OntologyDef) -> BTreeSet<String> {
    def.diagnostics()
        .iter()
        .filter(|d| d.section() == "metrics" && d.severity() == Severity::Error)
        .filter_map(|d| d.element().and_then(|i| def.metrics.get(i)))
        .map(|m| m.id.clone())
        .collect()
}

fn plan_metric(
    def: &OntologyDef,
    m: &MetricDef,
    q: &Question,
    failing: &BTreeSet<String>,
    out: &mut BTreeSet<Finding>,
) -> Option<MetricPlan> {
    let before = out.len();
    let mut no = |c: Category, msg: String| {
        out.insert(finding(c, msg));
    };
    if !matches!(
        m.status,
        DefinitionStatus::Published | DefinitionStatus::Certified
    ) {
        no(
            Category::MetricUndefined,
            format!("metric '{}' is {:?}, not published", m.id, m.status).to_lowercase(),
        );
    }
    if failing.contains(&m.id) {
        no(
            Category::MetricUndefined,
            format!("metric '{}' fails its ontology checks", m.id),
        );
    }
    let time_asked = q
        .time
        .as_ref()
        .is_some_and(|t| t.grain.is_some() || t.from.is_some() || t.to.is_some());
    let grain_asked = q.time.as_ref().is_some_and(|t| t.grain.is_some());
    if matches!(m.aggregation, Some(Aggregation::SemiAdditive { .. })) && !grain_asked {
        no(
            Category::TimeRangeUnsupported,
            format!(
                "metric '{}' is semi-additive: it cannot be summed across time, so the question needs a time grain",
                m.id
            ),
        );
    }
    let time_type = match &m.time {
        Some(TimeSemantics {
            time: SemanticRef::Property { property, .. },
            ..
        }) => def
            .property_defs
            .get(property)
            .map(|p| p.value_type.as_str()),
        _ => None,
    };
    let grain = q.time.as_ref().and_then(|t| t.grain.as_deref());
    // a date-timed metric is windowed by dates: an instant bound compares a date to an instant
    let instant_bound = q.time.as_ref().is_some_and(|t| {
        [&t.from, &t.to]
            .into_iter()
            .flatten()
            .any(|b| parse_date(b).is_none())
    });
    if time_type == Some("Date") && instant_bound {
        no(
            Category::TimeRangeUnsupported,
            format!(
                "metric '{}' is timed by a date: its window bounds are dates",
                m.id
            ),
        );
    }
    let semi = matches!(m.aggregation, Some(Aggregation::SemiAdditive { .. }));
    if semi && grain == Some("hour") {
        no(
            Category::TimeRangeUnsupported,
            format!(
                "metric '{}' is semi-additive: it picks rows per day or coarser",
                m.id
            ),
        );
    } else if time_type == Some("Date") && grain == Some("hour") {
        no(
            Category::TimeRangeUnsupported,
            format!("metric '{}' is timed by a date, which has no hours", m.id),
        );
    }
    // a semi-additive metric picks one row per bucket: a window selects whole buckets
    if let (Some(Aggregation::SemiAdditive { .. }), Some(t), Some(g)) =
        (&m.aggregation, &q.time, grain)
    {
        let whole = |b: &Option<String>| match b {
            None => true,
            Some(b) => parse_date(b).is_some_and(|d| bucket_start(d, g).is_ok_and(|s| s == d)),
        };
        if !whole(&t.from) || !whole(&t.to) {
            no(
                Category::TimeRangeUnsupported,
                format!(
                    "metric '{}' is semi-additive: the window must start and end on whole {g} buckets, as dates",
                    m.id
                ),
            );
        }
    }
    if time_asked && m.time.is_none() {
        no(
            Category::TimeRangeUnsupported,
            format!("metric '{}' has no time to window or bucket by", m.id),
        );
    }
    // the dimensions the question names, each a property the metric declares
    let mut keys = Vec::new();
    let named = |what: String, id: &str, no: &mut dyn FnMut(Category, String)| {
        let Some(d) = def.dimensions.iter().find(|d| d.id == id) else {
            no(
                Category::ConceptAbsent,
                format!("{what} names no dimension the ontology defines"),
            );
            return None;
        };
        if !m.dimensions.iter().any(|x| x == id) {
            no(
                Category::MetricUndefined,
                format!("metric '{}' does not declare dimension '{}'", m.id, d.id),
            );
            return None;
        }
        match &d.property {
            SemanticRef::Property { class, property } => Some((class.clone(), property.clone())),
            _ => {
                no(
                    Category::MetricUndefined,
                    format!("dimension '{}' is not a property", d.id),
                );
                None
            }
        }
    };
    for (i, g) in q.group_by.iter().enumerate() {
        if let Some((class, property)) = named(format!("group_by[{i}]"), g, &mut no) {
            keys.push(GroupKey {
                dimension: g.clone(),
                class,
                property,
            });
        }
    }
    let mut filters = Vec::new();
    for (i, f) in q.filters.iter().enumerate() {
        if let Some((class, property)) = named(format!("filters[{i}]"), &f.dimension, &mut no) {
            filters.push(PlannedFilter {
                dimension: f.dimension.clone(),
                class,
                property,
                op: f.op,
                value: f.value.clone(),
            });
        }
    }
    let exprs: Vec<&MetricExpr> = std::iter::once(&m.expression)
        .chain(&m.filters)
        .flat_map(nodes)
        .collect();
    let parts: BTreeSet<&str> = exprs
        .iter()
        .filter_map(|e| match e {
            MetricExpr::Metric(r) => Some(r.as_str()),
            _ => None,
        })
        .collect();
    let body = if parts.is_empty() {
        base(def, m, &exprs, &keys, &filters, out).map(PlanBody::Base)
    } else {
        if exprs
            .iter()
            .any(|e| matches!(e, MetricExpr::Property { .. }))
        {
            out.insert(finding(
                Category::MetricUndefined,
                format!("metric '{}' mixes metric references and properties", m.id),
            ));
        }
        let mut planned = Vec::new();
        for id in parts {
            match def.metrics.iter().find(|x| x.id == id) {
                Some(part) => planned.extend(plan_metric(def, part, q, failing, out)),
                None => {
                    out.insert(finding(
                        Category::MetricUndefined,
                        format!("metric '{}' refers to no metric '{id}'", m.id),
                    ));
                }
            }
        }
        // parts read in different zones or by different times bucket and window different rows:
        // combining them answers no question about time
        if q.time.is_some() {
            let mut leaves = Vec::new();
            let mut todo: Vec<&MetricPlan> = planned.iter().collect();
            while let Some(p) = todo.pop() {
                match &p.body {
                    PlanBody::Base(_) => leaves.push(p.metric.as_str()),
                    PlanBody::Derived(parts) => todo.extend(parts),
                }
            }
            let times: Vec<Option<&TimeSemantics>> = leaves
                .iter()
                .filter_map(|id| def.metrics.iter().find(|x| x.id == *id))
                .map(|x| x.time.as_ref())
                .collect();
            if times.windows(2).any(|w| w[0] != w[1]) {
                out.insert(finding(
                    Category::MetricUndefined,
                    format!(
                        "metric '{}' combines parts timed differently: no question about time fits it",
                        m.id
                    ),
                ));
            }
        }
        Some(PlanBody::Derived(planned))
    };
    let body = body?;
    (out.len() == before).then(|| MetricPlan {
        metric: m.id.clone(),
        digest: policy_digest(&m.to_value()),
        group_by: keys,
        filters,
        time: q.time.clone(),
        body,
        question: q.clone(),
    })
}

/// One edge of the join graph: rows of container `from` name one row of container `to`.
struct Edge<'d> {
    from: &'d MappingEntry,
    rel: &'d str,
    to: &'d MappingEntry,
    /// The relationship's declared cardinality lets a row name several targets.
    fans_out: bool,
}

fn base(
    def: &OntologyDef,
    m: &MetricDef,
    exprs: &[&MetricExpr],
    keys: &[GroupKey],
    filters: &[PlannedFilter],
    out: &mut BTreeSet<Finding>,
) -> Option<BasePlan> {
    let grain = match m.grain.as_slice() {
        [SemanticRef::Class(c)] => c.clone(),
        _ => {
            out.insert(finding(
                Category::MetricUndefined,
                format!("metric '{}' has no single grain class", m.id),
            ));
            return None;
        }
    };
    // every property the metric reads, by class: its expression, filters, time and codes
    let mut reads: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut read = |c: &str, p: &str| {
        reads
            .entry(c.to_string())
            .or_default()
            .insert(p.to_string());
    };
    for e in exprs {
        if let MetricExpr::Property { class, property } = e {
            read(class, property);
            if let Some(code) = def
                .property_defs
                .get(property)
                .and_then(|p| p.currency_property.as_deref())
            {
                read(class, code);
            }
        }
    }
    if let Some(TimeSemantics {
        time: SemanticRef::Property { class, property },
        ..
    }) = &m.time
    {
        read(class, property);
    }
    // a semi-additive metric picks rows per entity: its entity is read (and authorized) too
    if let Some(Aggregation::SemiAdditive {
        entity: SemanticRef::Property { class, property },
        ..
    }) = &m.aggregation
    {
        read(class, property);
    }
    for (c, p) in keys
        .iter()
        .map(|k| (&k.class, &k.property))
        .chain(filters.iter().map(|f| (&f.class, &f.property)))
    {
        read(c, p);
    }
    reads.entry(grain.clone()).or_default();
    let mut mapped: BTreeMap<&str, Vec<&MappingEntry>> = BTreeMap::new();
    for e in &def.mappings {
        mapped.entry(e.class.as_str()).or_default().push(e);
    }
    for v in mapped.values_mut() {
        v.sort_by(|a, b| a.physical_type.cmp(&b.physical_type));
    }
    let before = out.len();
    let mut containers = BTreeMap::new();
    for c in reads.keys() {
        match mapped.get(c.as_str()) {
            Some(v) => {
                containers.insert(
                    c.clone(),
                    v.iter()
                        .map(|e| e.physical_type.clone())
                        .collect::<Vec<_>>(),
                );
            }
            None => {
                out.insert(finding(
                    Category::Unmapped,
                    format!("class '{c}' has no mapping"),
                ));
            }
        }
    }
    if out.len() != before {
        return None;
    }
    let edges = edges(def);
    let mut joins: Vec<Join> = Vec::new();
    let mut reached: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    let mut targets: Vec<(usize, &str, Vec<(&str, &str, &str)>)> = Vec::new();
    for target in reads.keys().filter(|c| **c != grain) {
        if let Some(route) = route(&edges, &mapped, &grain, target, out) {
            targets.push((route.len(), target, route));
        }
    }
    if out.len() != before {
        return None;
    }
    targets.sort();
    for (_, _, route) in targets {
        for (from, rel, to) in route {
            match reached.get(to) {
                Some(&(f, r)) if (f, r) == (from, rel) => {}
                Some(_) => {
                    out.insert(finding(
                        Category::Ambiguous,
                        format!("class '{to}' is reached from '{grain}' by two routes"),
                    ));
                    return None;
                }
                None => {
                    reached.insert(to, (from, rel));
                    joins.push(Join {
                        from: from.to_string(),
                        relationship: rel.to_string(),
                        to: to.to_string(),
                    });
                }
            }
        }
    }
    // rate tables: read through the same scope and mask, never joined
    let mut rates: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for e in exprs {
        if let MetricExpr::Call { function, args } = e {
            if let (
                true,
                Some(MetricExpr::Literal {
                    value: Literal::Text(t),
                    ..
                }),
            ) = (function == "convert_currency", args.get(2))
            {
                let listed = |p: &str| {
                    def.classes
                        .get(t)
                        .is_some_and(|c| c.properties.iter().any(|x| x == p))
                };
                let props = RATE_PROPERTIES
                    .iter()
                    .filter(|p| listed(p))
                    .map(|p| p.to_string());
                rates.entry(t.clone()).or_default().extend(props);
            }
        }
    }
    for c in rates.keys() {
        match mapped.get(c.as_str()) {
            Some(v) => {
                containers.insert(
                    c.clone(),
                    v.iter()
                        .map(|e| e.physical_type.clone())
                        .collect::<Vec<_>>(),
                );
            }
            None => {
                out.insert(finding(
                    Category::Unmapped,
                    format!("rate table '{c}' has no mapping"),
                ));
                return None;
            }
        }
    }
    let mut columns = BTreeMap::new();
    for (class, props) in reads.iter().chain(&rates) {
        for e in mapped.get(class.as_str()).into_iter().flatten() {
            let renamed = e.physical_columns();
            let cols: &mut BTreeMap<String, String> =
                columns.entry(e.physical_type.clone()).or_default();
            for p in props {
                cols.insert(p.clone(), renamed.get(p).unwrap_or(p).clone());
            }
        }
    }
    // a class a route only passes through is read too: its link columns
    for j in &joins {
        if let Some(v) = mapped.get(j.to.as_str()) {
            containers
                .entry(j.to.clone())
                .or_insert_with(|| v.iter().map(|e| e.physical_type.clone()).collect());
        }
    }
    let link_columns = link_columns(&def.mappings, &joins);
    Some(BasePlan {
        grain,
        joins,
        containers,
        reads,
        rates,
        columns,
        link_columns,
    })
}

/// Every declared link edge between mapped containers, in a fixed order.
fn edges(def: &OntologyDef) -> Vec<Edge<'_>> {
    let mut out = Vec::new();
    for from in &def.mappings {
        for l in &from.links {
            for to in def
                .mappings
                .iter()
                .filter(|t| t.physical_type == l.target_type)
            {
                let declared = def
                    .relationship(&l.name, Some(&from.class))
                    .filter(|r| r.range.as_deref() == Some(to.class.as_str()));
                if let Some(r) = declared {
                    out.push(Edge {
                        from,
                        rel: l.name.as_str(),
                        to,
                        fans_out: matches!(
                            r.cardinality,
                            Some(Cardinality::OneToMany | Cardinality::ManyToMany)
                        ),
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| {
        (&a.from.physical_type, a.rel, &a.to.physical_type).cmp(&(
            &b.from.physical_type,
            b.rel,
            &b.to.physical_type,
        ))
    });
    out
}

type Route<'d> = Vec<(&'d str, &'d str, &'d str)>;

/// The one class-level route from `grain` to `target`, taken by every grain container.
fn route<'d>(
    edges: &[Edge<'d>],
    mapped: &BTreeMap<&str, Vec<&'d MappingEntry>>,
    grain: &str,
    target: &'d str,
    out: &mut BTreeSet<Finding>,
) -> Option<Route<'d>> {
    let max_depth = mapped.len();
    let mut chosen: Option<(&str, Route<'d>)> = None;
    for start in mapped.get(grain).into_iter().flatten() {
        let mut found: BTreeSet<Route<'d>> = BTreeSet::new();
        let (mut fanned, mut capped, mut count, mut steps) = (false, false, 0usize, 0usize);
        // depth-first over containers, never visiting a class twice
        let mut stack: Vec<(&MappingEntry, Route<'d>, bool)> = vec![(start, Vec::new(), false)];
        while let Some((at, path, fan)) = stack.pop() {
            steps += 1;
            if steps > MAX_STEPS {
                capped = true;
                break;
            }
            if at.class == target {
                count += 1;
                if count > MAX_ROUTES {
                    capped = true;
                    break;
                }
                if fan {
                    fanned = true;
                } else {
                    found.insert(path);
                }
                continue;
            }
            if path.len() >= max_depth {
                continue;
            }
            for e in edges.iter().rev().filter(|e| std::ptr::eq(e.from, at)) {
                let visited = e.to.class == grain || path.iter().any(|(_, _, c)| *c == e.to.class);
                if !visited {
                    let mut next = path.clone();
                    next.push((e.from.class.as_str(), e.rel, e.to.class.as_str()));
                    stack.push((e.to, next, fan || e.fans_out));
                }
            }
        }
        let names = |r: &Route| {
            r.iter()
                .map(|(_, rel, _)| *rel)
                .collect::<Vec<_>>()
                .join(">")
        };
        if capped {
            out.insert(finding(
                Category::Ambiguous,
                format!("too many routes lead from '{grain}' to '{target}' to choose one"),
            ));
            return None;
        }
        let route = match found.len() {
            1 => found.into_iter().next().expect("one"),
            0 => {
                let msg = if fanned || reaches(edges, target, grain) {
                    format!(
                        "'{target}' is reached from '{grain}' only along a path that fans out \
                         (1:N) and would double-count"
                    )
                } else {
                    format!("no declared N:1 relationship leads from '{grain}' to '{target}'")
                };
                out.insert(finding(Category::RelationshipMissing, msg));
                return None;
            }
            _ => {
                let all: Vec<String> = found.iter().map(names).collect();
                out.insert(finding(
                    Category::Ambiguous,
                    format!(
                        "several routes lead from '{grain}' to '{target}': {}",
                        all.join(", ")
                    ),
                ));
                return None;
            }
        };
        match &chosen {
            Some((_, r)) if *r != route => {
                let first = chosen.as_ref().map(|(c, _)| *c).unwrap_or_default();
                out.insert(finding(
                    Category::Ambiguous,
                    format!(
                        "containers '{first}' and '{}' reach '{target}' by different routes",
                        start.physical_type
                    ),
                ));
                return None;
            }
            Some(_) => {}
            None => chosen = Some((start.physical_type.as_str(), route)),
        }
    }
    chosen.map(|(_, r)| r)
}

/// `source_inaccessible` for each class of `plan` holding a column `is_hidden(container, column)`
/// hides from the caller: decided on the plan alone, before any row is read.
pub fn hidden(plan: &MetricPlan, is_hidden: impl Fn(&str, &str) -> bool) -> Vec<Finding> {
    let mut out = BTreeSet::new();
    let mut todo = vec![plan];
    while let Some(p) = todo.pop() {
        match &p.body {
            PlanBody::Derived(parts) => todo.extend(parts),
            PlanBody::Base(b) => {
                for (class, containers) in &b.containers {
                    let blocked = containers.iter().any(|c| {
                        let read = b.columns.get(c).into_iter().flat_map(|m| m.values());
                        let keys = b.link_columns.get(c).into_iter().flatten();
                        read.chain(keys).any(|col| is_hidden(c, col))
                    });
                    if blocked {
                        out.insert(finding(
                            Category::SourceInaccessible,
                            format!("the question needs a property of '{class}' you may not read"),
                        ));
                    }
                }
            }
        }
    }
    out.into_iter().collect()
}

/// The stored columns each join matches on: the link's column on every source container and
/// its target column on the container it points at.
fn link_columns(mappings: &[MappingEntry], joins: &[Join]) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for j in joins {
        for from in mappings.iter().filter(|m| m.class == j.from) {
            for l in from.links.iter().filter(|l| l.name == j.relationship) {
                let to = mappings
                    .iter()
                    .filter(|t| t.class == j.to && t.physical_type == l.target_type);
                for t in to {
                    out.entry(from.physical_type.clone())
                        .or_default()
                        .insert(l.column.clone());
                    out.entry(t.physical_type.clone())
                        .or_default()
                        .insert(l.target_column.clone());
                }
            }
        }
    }
    out
}

/// Whether class `from` reaches class `to` along declared links (the reverse of a fan-out).
fn reaches(edges: &[Edge], from: &str, to: &str) -> bool {
    let mut seen = BTreeSet::from([from]);
    let mut todo = vec![from];
    while let Some(c) = todo.pop() {
        for e in edges.iter().filter(|e| e.from.class == c) {
            if e.to.class == to {
                return true;
            }
            if seen.insert(e.to.class.as_str()) {
                todo.push(e.to.class.as_str());
            }
        }
    }
    false
}
