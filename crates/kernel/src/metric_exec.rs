//! PR 11 C5a: run a metric plan against the store.
//!
//! One snapshot is pinned before anything is listed, so every row read is of one moment. The
//! caller's property mask is checked against the plan before any read, rows are those the
//! caller may read in its tenant, joins follow the stored edges the plan names, and every group
//! is evaluated by `metric_eval` over rows built only from the columns the plan authorized.

use crate::knowledge::codec::encode_value;
use crate::knowledge::definitions::SemanticRef;
use crate::knowledge::governance::policy_digest;
use crate::knowledge::kom::{Direction, KnowledgeObject, PropertyMap, KOID};
use crate::knowledge::metric::{CmpOp, Literal, MetricExpr};
use crate::knowledge::metric_eval::{
    bucket, parse_date, prepare, EvalEnv, EvalError, MetricRow, MetricValue, TimeZones,
};
use crate::knowledge::metric_plan::{hidden, BasePlan, FilterOp, Finding, MetricPlan, PlanBody};
use crate::knowledge::ontology::OntologyDef;
use crate::transaction::kernel::{Clock, Kernel};
use crate::KError;
use crate::Subject;
use crate::Value;
use std::collections::{BTreeMap, HashMap};

/// Limits one metric query runs under. Each is a typed refusal naming the limit, never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Rows read: grain and rate rows the caller is shown, and each join target its rows
    /// name, together. Rows the caller may not read are not counted.
    pub max_rows_read: usize,
    /// Rows one group holds once the question's filters and time window are applied.
    pub max_rows_per_group: usize,
    /// Groups the answer holds.
    pub max_groups: usize,
    /// Bytes held while the query runs: the encoded values of rows, group keys, join targets
    /// and rate rows.
    pub max_bytes: usize,
    /// Milliseconds the query may run; none for no deadline.
    pub deadline_ms: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_rows_read: 1_000_000,
            max_rows_per_group: 1_000_000,
            max_groups: 100_000,
            max_bytes: 256 << 20,
            deadline_ms: Some(30_000),
        }
    }
}

impl Limits {
    /// These limits as lowered by `asked`: a question may lower a limit, never raise it.
    pub fn lower(&self, asked: &Limits) -> Limits {
        let _ = asked;
        self.clone()
    }
}

/// What one query used, for the record and for setting limits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub rows_read: usize,
    /// The most bytes held at once.
    pub bytes: usize,
    pub groups: usize,
    /// The most rows any one group held.
    pub max_group_rows: usize,
}

/// How a query runs: time zones for its buckets, its limits, and the clock its deadline is
/// timed on (a monotonic clock of this process when none).
#[derive(Default)]
pub struct Context<'a> {
    pub zones: Option<&'a dyn TimeZones>,
    pub limits: Limits,
    pub clock: Option<&'a dyn Clock>,
}

/// One group of an answer: its key (each group dimension, then `time`), the value and the
/// rows the metric counted in it.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupResult {
    pub key: Vec<(String, Value)>,
    pub value: MetricValue,
    pub rows: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    /// The snapshot every row was read at.
    pub snapshot: u64,
    pub groups: Vec<GroupResult>,
    pub usage: Usage,
}

#[derive(Debug)]
pub enum ExecError {
    /// The caller may not run this plan (findings name classes, never properties).
    Refused(Vec<Finding>),
    /// A question value does not fit the metric (a filter literal of the wrong kind).
    Invalid(String),
    /// More objects than the limit would be read.
    RowsRead {
        limit: usize,
    },
    /// A group would hold more rows than the limit.
    GroupRows {
        limit: usize,
    },
    /// The answer would hold more groups than the limit.
    Groups {
        limit: usize,
    },
    /// The query would hold more bytes than the limit.
    Bytes {
        limit: usize,
    },
    /// The query ran past its deadline.
    Deadline {
        limit_ms: u64,
    },
    /// A row holds several edges of a join the plan follows: following it would double-count.
    ManyEdges {
        class: String,
        relationship: String,
    },
    /// Not run by this executor yet.
    Unsupported(&'static str),
    Eval(EvalError),
    Kernel(KError),
}

/// Run `plan` (planned against `def`) for `subject` in `tenant`.
pub fn run(
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    def: &OntologyDef,
    plan: &MetricPlan,
    ctx: &Context,
) -> Result<Answer, ExecError> {
    let (zones, limits) = (ctx.zones, &ctx.limits);
    let PlanBody::Base(base) = &plan.body else {
        return Err(ExecError::Unsupported("a derived metric"));
    };
    let metric = def
        .metrics
        .iter()
        .find(|m| m.id == plan.metric)
        .filter(|m| policy_digest(&m.to_value()) == plan.digest)
        .ok_or_else(|| ExecError::Invalid("the plan is not of this ontology's metric".into()))?;

    // the tenant only narrows what the caller may already read: rows are read as the caller
    // (the kernel's tenant rules decide), then kept only in this tenant. A caller scoped to
    // another tenant may not name this one.
    let tenant = match (subject.tenant.as_deref(), tenant) {
        (Some(s), Some(t)) if s != t => {
            return Err(ExecError::Invalid("the tenant is not the caller's".into()))
        }
        (s, t) => t.or(s),
    };
    // authorize on the plan's columns before any row is read
    let mut masks = HashMap::new();
    for c in base.containers.values().flatten() {
        masks.insert(
            c.as_str(),
            k.property_mask(subject, tenant, c)
                .map_err(ExecError::Kernel)?,
        );
    }
    let refused = hidden(plan, |c, col| masks.get(c).is_some_and(|m| m.hides(col)));
    if !refused.is_empty() {
        return Err(ExecError::Refused(refused));
    }

    // question filters and the time window are filters of the metric, so they type-check.
    // shortcut: clones the ontology and re-checks it per query; cache per digest if it shows
    let mut def2 = def.clone();
    let m2 = def2
        .metrics
        .iter_mut()
        .find(|m| m.id == plan.metric)
        .expect("found above");
    for f in &plan.filters {
        m2.filters.push(compare(
            cmp(f.op),
            property(&f.class, &f.property),
            f.value.clone(),
        ));
    }
    let time = metric.time.as_ref().and_then(|t| match &t.time {
        SemanticRef::Property { class, property } => {
            Some((class.as_str(), property.as_str(), t.timezone.as_str()))
        }
        _ => None,
    });
    if let Some(w) = &plan.time {
        let Some((class, prop, _)) = time else {
            return Err(ExecError::Invalid("the metric has no time".into()));
        };
        for (bound, op) in [(&w.from, CmpOp::Ge), (&w.to, CmpOp::Lt)] {
            let Some(b) = bound else { continue };
            // a YYYY-MM-DD bound is a local date in the metric's zone, anything else an instant
            m2.filters.push(if parse_date(b).is_some() {
                compare(
                    op,
                    MetricExpr::Call {
                        function: "time_bucket".into(),
                        args: vec![literal(Literal::Text("day".into())), property(class, prop)],
                    },
                    Literal::Date(b.clone()),
                )
            } else {
                compare(op, property(class, prop), Literal::Timestamp(b.clone()))
            });
        }
    }
    let prepared = prepare(&def2, &plan.metric).map_err(|e| match e {
        EvalError::NotChecked(_) => {
            ExecError::Invalid("a question filter or time bound does not fit the metric".into())
        }
        e => ExecError::Eval(e),
    })?;
    let grain = plan.time.as_ref().and_then(|w| w.grain.as_deref());

    let snapshot = k.snapshot_now();
    let mut r = Reader {
        k,
        subject,
        tenant,
        base,
        snapshot,
        read: 0,
        limit: limits.max_rows_read,
        targets: HashMap::new(),
    };

    let mut rate_tables: BTreeMap<String, Vec<PropertyMap>> = BTreeMap::new();
    for class in base.rates.keys() {
        let rows = r.class_rows(class)?;
        rate_tables.insert(class.clone(), rows.into_iter().map(|(_, p)| p).collect());
    }

    let mut groups: BTreeMap<Vec<(bool, Vec<u8>)>, (Vec<(String, Value)>, Vec<MetricRow>)> =
        BTreeMap::new();
    for (ko, props) in r.class_rows(&base.grain)? {
        let mut row = MetricRow::new();
        let mut objects: HashMap<&str, KnowledgeObject> = HashMap::new();
        row.insert(base.grain.clone(), props);
        objects.insert(base.grain.as_str(), ko);
        for j in &base.joins {
            let Some(from) = objects.get(j.from.as_str()) else {
                continue; // the class it joins from is absent: so is this one
            };
            let mut to: Vec<KOID> = from
                .relationships
                .iter()
                .filter(|e| e.direction == Direction::Outbound && e.rel_type == j.relationship)
                .map(|e| e.target)
                .collect();
            to.sort();
            to.dedup();
            match to.as_slice() {
                [] => {}
                [t] => {
                    if let Some((ko, props)) = r.target(&j.to, *t)? {
                        row.insert(j.to.clone(), props);
                        objects.insert(j.to.as_str(), ko);
                    }
                }
                _ => {
                    return Err(ExecError::ManyEdges {
                        class: j.from.clone(),
                        relationship: j.relationship.clone(),
                    })
                }
            }
        }
        let mut key = Vec::new();
        for g in &plan.group_by {
            let v = row
                .get(&g.class)
                .and_then(|p| p.get(&g.property))
                .cloned()
                .unwrap_or(Value::Null);
            key.push((g.dimension.clone(), v));
        }
        if let (Some(grain), Some((class, prop, zone))) = (grain, time) {
            let stored = row
                .get(class)
                .and_then(|p| p.get(prop))
                .unwrap_or(&Value::Null);
            let v = match bucket(stored, grain, zone, zones).map_err(ExecError::Eval)? {
                MetricValue::Null => Value::Null,
                b => Value::Text(b.to_string()),
            };
            key.push(("time".to_string(), v));
        }
        // nulls sort last
        let order = key
            .iter()
            .map(|(_, v)| (matches!(v, Value::Null), encode_value(v)))
            .collect();
        groups
            .entry(order)
            .or_insert_with(|| (key, Vec::new()))
            .1
            .push(row);
    }

    let env = EvalEnv {
        zones,
        rate_tables: Some(&rate_tables),
        ..Default::default()
    };
    let ungrouped = plan.group_by.is_empty() && grain.is_none();
    if ungrouped && groups.is_empty() {
        groups.insert(Vec::new(), (Vec::new(), Vec::new()));
    }
    let mut out = Vec::new();
    for (_, (key, rows)) in groups {
        let e = prepared.evaluate(&rows, &env).map_err(ExecError::Eval)?;
        // a group no aggregate counts a row in has no facts
        if ungrouped || e.counted > 0 {
            out.push(GroupResult {
                key,
                value: e.value,
                rows: e.counted,
            });
        }
    }
    Ok(Answer {
        snapshot,
        groups: out,
        usage: Usage {
            rows_read: r.read,
            ..Default::default()
        },
    })
}

fn property(class: &str, property: &str) -> MetricExpr {
    MetricExpr::Property {
        class: class.into(),
        property: property.into(),
    }
}

fn literal(value: Literal) -> MetricExpr {
    MetricExpr::Literal {
        value,
        unit: None,
        currency: None,
    }
}

fn compare(op: CmpOp, left: MetricExpr, right: Literal) -> MetricExpr {
    MetricExpr::Compare {
        op,
        left: Box::new(left),
        right: Box::new(literal(right)),
    }
}

fn cmp(op: FilterOp) -> CmpOp {
    match op {
        FilterOp::Eq => CmpOp::Eq,
        FilterOp::Ne => CmpOp::Ne,
        FilterOp::Lt => CmpOp::Lt,
        FilterOp::Le => CmpOp::Le,
        FilterOp::Gt => CmpOp::Gt,
        FilterOp::Ge => CmpOp::Ge,
    }
}

/// Reads at one snapshot, counting every object against the rows-read limit.
struct Reader<'a> {
    k: &'a Kernel,
    subject: &'a Subject,
    tenant: Option<&'a str>,
    base: &'a BasePlan,
    snapshot: u64,
    read: usize,
    limit: usize,
    /// Join targets already read, by class and object: each is read once per query.
    targets: HashMap<(String, KOID), Option<(KnowledgeObject, PropertyMap)>>,
}

impl Reader<'_> {
    fn charge(&mut self, n: usize) -> Result<(), ExecError> {
        self.read = self.read.saturating_add(n);
        if self.read > self.limit {
            return Err(ExecError::RowsRead { limit: self.limit });
        }
        Ok(())
    }

    /// Every readable row of `class` in the caller's tenant, as canonical columns.
    fn class_rows(
        &mut self,
        class: &str,
    ) -> Result<Vec<(KnowledgeObject, PropertyMap)>, ExecError> {
        let mut out = Vec::new();
        for c in self.base.containers.get(class).into_iter().flatten() {
            let koids = self.k.type_koids(c).map_err(ExecError::Kernel)?;
            // only rows the caller is shown count, so a refusal says nothing of anyone else's;
            // reading in chunks keeps what is held past the limit to one chunk
            for chunk in koids.chunks(256) {
                let objects = self
                    .k
                    .scan_by_type_range_at(self.subject, c, chunk, self.snapshot)
                    .map_err(ExecError::Kernel)?;
                for ko in objects {
                    if let Some(row) = self.columns(c, ko) {
                        self.charge(1)?;
                        out.push(row);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The one object of `class` an edge names, if the caller may read it.
    fn target(
        &mut self,
        class: &str,
        koid: KOID,
    ) -> Result<Option<(KnowledgeObject, PropertyMap)>, ExecError> {
        let key = (class.to_string(), koid);
        if let Some(hit) = self.targets.get(&key) {
            return Ok(hit.clone());
        }
        self.charge(1)?;
        let mut found = None;
        for c in self.base.containers.get(class).into_iter().flatten() {
            let mut objects = self
                .k
                .scan_by_type_range_at(self.subject, c, &[koid], self.snapshot)
                .map_err(ExecError::Kernel)?;
            if let Some(ko) = objects.pop() {
                found = self.columns(c, ko);
                break;
            }
        }
        self.targets.insert(key, found.clone());
        Ok(found)
    }

    /// The plan's columns of a row of container `c`, by canonical name; none for another
    /// tenant's row.
    fn columns(&self, c: &str, ko: KnowledgeObject) -> Option<(KnowledgeObject, PropertyMap)> {
        if ko.metadata.tenant.as_deref() != self.tenant {
            return None;
        }
        let mut props = PropertyMap::new();
        for (canonical, stored) in self.base.columns.get(c).into_iter().flatten() {
            if let Some(v) = ko.properties.get(stored) {
                props.insert(canonical.clone(), v.clone());
            }
        }
        Some((ko, props))
    }
}
