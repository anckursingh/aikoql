//! PR 11 C5a: run a metric plan against the store.
//!
//! One snapshot is pinned before anything is listed, so every row read is of one moment. The
//! caller's property mask is checked against the plan before any read, rows are those the
//! caller may read in its tenant, joins follow the stored edges the plan names, and every group
//! is evaluated by `metric_eval` over rows built only from the columns the plan authorized.

use crate::knowledge::codec::encode_value;
use crate::knowledge::definitions::SemanticRef;
use crate::knowledge::definitions::{Aggregation, MetricDef, PeriodValue};
use crate::knowledge::kom::{Direction, KnowledgeObject, PropertyMap, KOID, KOID_LEN};
use crate::knowledge::metric::{CmpOp, Literal, MetricExpr};
use crate::knowledge::metric_eval::{
    bucket, bucket_start, local_day, next_bucket, parse_date, prepare, prepare_derived, EvalEnv,
    EvalError, EvalWarning, Instant, MetricRow, MetricValue, Prepared, TimeZones,
};
use crate::knowledge::metric_plan::{
    hidden, plan, BasePlan, Category, FilterOp, Finding, MetricPlan, PlanBody, PlanError, Question,
};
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
    /// Groups formed while grouping, before the groups with no facts are dropped: the bound
    /// on what is held, so it may count a group the answer does not list.
    pub max_groups: usize,
    /// Bytes held while the query runs: the encoded values of rows, group keys, join targets
    /// and rate rows.
    pub max_bytes: usize,
    /// Milliseconds the query may run; none for no deadline.
    pub deadline_ms: Option<u64>,
    /// Type-index entries the query may examine. Only the tenant's own index is walked, so the
    /// count depends on no one else's data. The server sets it and a question cannot lower it;
    /// the deadline is the caller's bound on work.
    pub max_index_entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_rows_read: 1_000_000,
            max_rows_per_group: 1_000_000,
            max_groups: 100_000,
            max_bytes: 256 << 20,
            deadline_ms: Some(30_000),
            max_index_entries: 10_000_000,
        }
    }
}

impl Limits {
    /// These limits as lowered by `asked`: a question may lower a limit, never raise it.
    pub fn lower(&self, asked: &Limits) -> Limits {
        Limits {
            max_rows_read: self.max_rows_read.min(asked.max_rows_read),
            max_rows_per_group: self.max_rows_per_group.min(asked.max_rows_per_group),
            max_groups: self.max_groups.min(asked.max_groups),
            max_bytes: self.max_bytes.min(asked.max_bytes),
            deadline_ms: match (self.deadline_ms, asked.deadline_ms) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            // the server's guard on index work, not the question's
            max_index_entries: self.max_index_entries,
        }
    }
}

/// What one query used, for the record and for setting limits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub rows_read: usize,
    /// The most bytes held at once.
    pub bytes: usize,
    /// Groups formed, listed or not.
    pub groups: usize,
    /// The most rows any one group held.
    pub max_group_rows: usize,
    /// Times a rate table was searched for a rate (a cached rate is not searched again).
    pub rate_lookups: usize,
}

/// How a query runs: time zones for its buckets, its limits, and the clock its deadline is
/// timed on (a monotonic clock of this process when none).
#[derive(Default)]
pub struct Context<'a> {
    pub zones: Option<&'a dyn TimeZones>,
    pub limits: Limits,
    pub clock: Option<&'a dyn Clock>,
    /// The stored ontology object (koid, version) `def` was read from, for the provenance. The
    /// run checks it before any row read: an ontology of the caller's scope, committed by the
    /// snapshot, whose stored definition equals `def`; otherwise the question is invalid.
    pub ontology: Option<(KOID, u64)>,
    /// The snapshot to read every row at: the caller reads `def` at the same one, so the answer
    /// is of one ontology version and one moment. Now when none.
    pub snapshot: Option<u64>,
}

/// One group of an answer: its key (each group dimension, then `time`), the value and the
/// rows the metric took a value from in it. Groups come in value order of their keys, nulls last.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupResult {
    pub key: Vec<(String, Value)>,
    pub value: MetricValue,
    pub rows: usize,
    /// Rows that passed the metric's filters, a null argument included: a group with none has
    /// no facts and is not listed, though its `rows` may be 0 when every value was null.
    pub facts: usize,
    /// What is worth saying about the value (a zero divisor made it null), each once.
    pub warnings: Vec<EvalWarning>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub groups: Vec<GroupResult>,
    pub usage: Usage,
    pub provenance: Provenance,
}

/// What an answer was computed from, so it can be reproduced and audited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Provenance {
    /// The ontology object and version the definitions came from, checked before any row read:
    /// stored in the caller's scope with exactly these definitions, and the version the
    /// kernel's active-version record named at the snapshot. `None` when the caller named none:
    /// the definitions were the caller's own, unverified, and the answer names no ontology.
    pub ontology: Option<(KOID, u64)>,
    /// Every metric the answer computed, with the digest of its definition, by id.
    pub metrics: Vec<(String, String)>,
    /// The snapshot every row was read at.
    pub snapshot: u64,
    /// The time-zone database version, when zones were given.
    pub tz_database: Option<String>,
    /// Each rate row a conversion used (in a filter or a value): table, row and its version.
    pub rate_rows: Vec<(String, KOID, u64)>,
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
    /// Two rows of one entity share the latest time of a semi-additive bucket; `at` names the
    /// metric's time property (`Class.property`), never a value.
    SemiAdditiveTie {
        at: String,
    },
    /// A row of a semi-additive metric has no entity; `at` names the entity property.
    SemiAdditiveEntity {
        at: String,
    },
    /// The query would examine more of its tenant's type-index entries than the server allows.
    /// Names no count and no tenant.
    IndexEntries,
    /// Not run by this executor yet.
    Unsupported(&'static str),
    Eval(EvalError),
    Kernel(KError),
}

impl ExecError {
    /// A stable, lower-case code for the outcome, as surfaces return it.
    pub fn code(&self) -> &'static str {
        match self {
            ExecError::Refused(_) => "unanswerable",
            ExecError::RowsRead { .. }
            | ExecError::GroupRows { .. }
            | ExecError::Groups { .. }
            | ExecError::Bytes { .. }
            | ExecError::Deadline { .. } => "evidence_insufficient",
            ExecError::SemiAdditiveTie { .. } => "semi_additive_tie",
            ExecError::SemiAdditiveEntity { .. } => "semi_additive_entity_missing",
            ExecError::ManyEdges { .. } => "fan_out",
            ExecError::IndexEntries => "scan_limit",
            ExecError::Unsupported(_) => "unsupported",
            ExecError::Invalid(_) => "invalid_question",
            ExecError::Eval(e) => e.code(),
            ExecError::Kernel(_) => "internal",
        }
    }

    /// The answerability findings this error stands for: a refusal's own, and
    /// `evidence_insufficient` for a budget the question needed more than. Budgets charge only
    /// rows the caller may read, so the finding says nothing about anyone else's data. The cap on
    /// index entries examined is the server's guard, not the question's budget, and has no
    /// finding.
    pub fn findings(&self) -> Vec<Finding> {
        let budget = match self {
            ExecError::Refused(f) => return f.clone(),
            ExecError::RowsRead { .. } => "rows read",
            ExecError::GroupRows { .. } => "rows per group",
            ExecError::Groups { .. } => "groups",
            ExecError::Bytes { .. } | ExecError::Eval(EvalError::DistinctBudget) => "memory",
            ExecError::Deadline { .. } => "time",
            _ => return Vec::new(),
        };
        vec![Finding {
            category: Category::EvidenceInsufficient,
            message: format!("answering needs more than the {budget} budget allows"),
        }]
    }
}

/// The check `query` runs before any row is read: the question plans against `def`, the tenant
/// is the caller's, and the caller may read every column the plan needs. A question with a
/// category is `Refused` with every finding that applies; a malformed one is `Invalid`.
pub fn answerable(
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    def: &OntologyDef,
    q: &Question,
    _ctx: &Context,
) -> Result<MetricPlan, ExecError> {
    let p = plan(def, q).map_err(|e| match e {
        PlanError::Invalid(m) => ExecError::Invalid(m),
        PlanError::Unanswerable(f) => ExecError::Refused(f),
    })?;
    admit(k, subject, tenant, &p)?;
    supported(def, &p)?;
    Ok(p)
}

/// The semi-additive metric `id`, with what it cannot sum over, its period value and entity.
type SemiAdditive<'d> = (&'d MetricDef, &'d [String], PeriodValue, &'d SemanticRef);

fn semi_additive<'d>(def: &'d OntologyDef, id: &str) -> Option<SemiAdditive<'d>> {
    let m = def.metrics.iter().find(|m| m.id == id)?;
    match &m.aggregation {
        Some(Aggregation::SemiAdditive {
            non_additive_over,
            period_value,
            entity,
        }) => Some((m, non_additive_over, *period_value, entity)),
        _ => None,
    }
}

/// What this executor evaluates: a semi-additive metric only over its own time, asked on its
/// own, with no currency conversion (the rate date of a carried row is not decided).
fn supported(def: &OntologyDef, plan: &MetricPlan) -> Result<(), ExecError> {
    for n in nodes(plan) {
        let Some((m, over, _, _)) = semi_additive(def, &n.metric) else {
            continue;
        };
        if !std::ptr::eq(n, plan) {
            return Err(ExecError::Unsupported(
                "a derived metric over a semi-additive part",
            ));
        }
        if over != ["time"] {
            return Err(ExecError::Unsupported("semi-additive over a dimension"));
        }
        let converts = std::iter::once(&m.expression)
            .chain(&m.filters)
            .flat_map(crate::knowledge::validate::nodes)
            .any(|e| matches!(e, MetricExpr::Call { function, .. } if function == "convert_currency"));
        if converts {
            return Err(ExecError::Unsupported(
                "a currency conversion in a semi-additive metric",
            ));
        }
    }
    Ok(())
}

/// Plan, check and run one question: `answerable`, then `run`.
pub fn query(
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    def: &OntologyDef,
    q: &Question,
    ctx: &Context,
) -> Result<Answer, ExecError> {
    let p = answerable(k, subject, tenant, def, q, ctx)?;
    run(k, subject, tenant, def, &p, ctx)
}

/// Group keys in value order, dimension by dimension: text by its characters, numbers by
/// value (an int and a float compared as numbers), nulls last. Values of different kinds that
/// are not both numbers keep a fixed kind order; an equal pair falls back to the stored bytes.
fn key_order(a: &[(String, Value)], b: &[(String, Value)]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Bool(_) => 0,
            Value::Int(_) | Value::Float(_) => 1,
            Value::Text(_) => 2,
            Value::Bytes(_) => 3,
            Value::List(_) => 4,
            Value::Map(_) => 5,
            Value::Null => 6,
        }
    }
    fn value(x: &Value, y: &Value) -> Ordering {
        let typed = match (x, y) {
            (Value::Bool(p), Value::Bool(q)) => p.cmp(q),
            (Value::Int(p), Value::Int(q)) => p.cmp(q),
            (Value::Float(p), Value::Float(q)) => p.total_cmp(q),
            (Value::Int(p), Value::Float(q)) => (*p as f64).total_cmp(q),
            (Value::Float(p), Value::Int(q)) => p.total_cmp(&(*q as f64)),
            (Value::Text(p), Value::Text(q)) => p.cmp(q),
            _ => rank(x).cmp(&rank(y)),
        };
        typed.then_with(|| encode_value(x).cmp(&encode_value(y)))
    }
    a.iter()
        .zip(b)
        .map(|((_, x), (_, y))| value(x, y))
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Every metric of `plan`, parts included.
fn nodes(plan: &MetricPlan) -> Vec<&MetricPlan> {
    let mut out = vec![plan];
    let mut i = 0;
    while i < out.len() {
        if let PlanBody::Derived(parts) = &out[i].body {
            out.extend(parts);
        }
        i += 1;
    }
    out
}

/// The tenant rows are kept in, once the caller may read every column `plan` needs.
///
/// The tenant only narrows what the caller may already read: rows are read as the caller (the
/// kernel's tenant rules decide), then kept only in this tenant. A caller scoped to another
/// tenant may not name this one. Columns are authorized before any row is read; a container
/// with no mask looked up refuses.
/// `def` is the stored ontology `koid` at `version`, in the caller's scope, and that version is
/// the one the kernel's active-version record named at `snapshot`: the answer names only the
/// active ontology its definition was read from.
fn stored_as(
    k: &Kernel,
    tenant: Option<&str>,
    def: &OntologyDef,
    koid: KOID,
    version: u64,
    snapshot: u64,
) -> Result<(), ExecError> {
    let refused = || ExecError::Invalid("the named ontology is not the one given".into());
    // the newest version by the snapshot names the type and the scope; an older one is the
    // active version only after a later save, so its history is read only then
    let Some(newest) = k.object_at(&koid, snapshot).map_err(ExecError::Kernel)? else {
        return Err(refused());
    };
    if newest.metadata.type_name != crate::knowledge::ontology::ONTOLOGY_TYPE
        || newest.metadata.tenant.as_deref() != tenant
    {
        return Err(refused());
    }
    let ko = if newest.version == version {
        newest
    } else {
        let system = Subject::with_roles("system", &["admin"]).internal();
        k.history(system, &koid)
            .map_err(ExecError::Kernel)?
            .into_iter()
            .find(|(ts, ko)| *ts <= snapshot && ko.version == version)
            .map(|(_, ko)| ko)
            .ok_or_else(refused)?
    };
    let stored = match OntologyDef::from_ko(&ko) {
        Ok(stored) if ko.metadata.tenant.as_deref() == tenant && stored == *def => stored,
        _ => return Err(refused()),
    };
    // and it is the version the kernel's active-version record named at the snapshot
    use crate::knowledge::governance::{active_pointer_koid, ActiveOntology};
    let pointer = active_pointer_koid(tenant, &stored.namespace, &koid);
    let active = k
        .object_at(&pointer, snapshot)
        .map_err(ExecError::Kernel)?
        .map(|r| ActiveOntology::of(&r))
        .transpose()
        .map_err(ExecError::Kernel)?;
    match active {
        Some(a) if a.ontology == koid && a.version == version => Ok(()),
        _ => Err(ExecError::Invalid(
            "the named ontology version was not active at the snapshot".into(),
        )),
    }
}

fn admit<'t>(
    k: &Kernel,
    subject: &'t Subject,
    tenant: Option<&'t str>,
    plan: &MetricPlan,
) -> Result<Option<&'t str>, ExecError> {
    let tenant = match (subject.tenant.as_deref(), tenant) {
        (Some(s), Some(t)) if s != t => {
            return Err(ExecError::Invalid("the tenant is not the caller's".into()))
        }
        // an unscoped caller without the admin role (direct or inherited) may act in no tenant:
        // the refusal names none, so an answer cannot say whether the tenant exists
        (None, Some(_)) if !k.holds_admin(subject) => {
            return Err(ExecError::Invalid(
                "a tenant is named for a caller scoped to none".into(),
            ))
        }
        (s, t) => t.or(s),
    };
    let mut masks = HashMap::new();
    for n in nodes(plan) {
        if let PlanBody::Base(b) = &n.body {
            for c in b.containers.values().flatten() {
                if !masks.contains_key(c.as_str()) {
                    let m = k
                        .property_mask(subject, tenant, c)
                        .map_err(ExecError::Kernel)?;
                    masks.insert(c.as_str(), m);
                }
            }
        }
    }
    let refused = hidden(plan, |c, col| masks.get(c).is_none_or(|m| m.hides(col)));
    if !refused.is_empty() {
        return Err(ExecError::Refused(refused));
    }
    Ok(tenant)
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
    // the deadline counts from the start of the call
    let timer = Timer::start(ctx.clock);
    let (zones, limits) = (ctx.zones, &ctx.limits);

    // the plan must be the one this ontology gives for its question, parts and digests
    // included, before anything is read: an edited or stale plan never runs
    if crate::knowledge::metric_plan::plan(def, &plan.question).as_ref() != Ok(plan) {
        return Err(ExecError::Invalid(
            "the plan is not of this ontology's metrics".into(),
        ));
    }
    let nodes = nodes(plan);
    timer.check(limits.deadline_ms)?;

    let tenant = admit(k, subject, tenant, plan)?;
    supported(def, plan)?;

    // question filters and the time window are filters of each base metric, so they
    // type-check. shortcut: clones the ontology and re-checks it per query; cache per digest
    // if it shows
    let mut def2 = def.clone();
    // a semi-additive metric's question filters apply to the row picked for each entity, and
    // its window selects buckets: before the pick only the metric's own filters run
    let mut def3 = def.clone();
    let mut filtered = std::collections::HashSet::new();
    for n in &nodes {
        let PlanBody::Base(_) = &n.body else { continue };
        if !filtered.insert(n.metric.as_str()) {
            continue; // a part met twice in the tree is filtered once
        }
        let m2 = def2
            .metrics
            .iter_mut()
            .find(|m| m.id == n.metric)
            .expect("checked above");
        let time = m2.time.as_ref().and_then(|t| match &t.time {
            SemanticRef::Property { class, property } => {
                Some((class.clone(), property.clone(), t.timezone.clone()))
            }
            _ => None,
        });
        // the question's own filters and window go first: cheap comparisons on the row decide
        // before the metric's filters convert anything, so a row the question excludes is never
        // converted (nor fails the query, nor enters the provenance)
        if semi_additive(def, &n.metric).is_some() {
            let m3 = def3
                .metrics
                .iter_mut()
                .find(|m| m.id == n.metric)
                .expect("checked above");
            m3.filters = n
                .filters
                .iter()
                .map(|f| compare(cmp(f.op), property(&f.class, &f.property), f.value.clone()))
                .collect();
            continue;
        }
        let own = std::mem::take(&mut m2.filters);
        for f in &n.filters {
            m2.filters.push(compare(
                cmp(f.op),
                property(&f.class, &f.property),
                f.value.clone(),
            ));
        }
        if let Some(w) = &n.time {
            let Some((class, prop, _)) = &time else {
                return Err(ExecError::Invalid("the metric has no time".into()));
            };
            for (bound, op) in [(&w.from, CmpOp::Ge), (&w.to, CmpOp::Lt)] {
                let Some(b) = bound else { continue };
                // a YYYY-MM-DD bound is a local date in the metric's zone, anything else an
                // instant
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
        m2.filters.extend(own);
    }
    let not_fit = |e| match e {
        EvalError::NotChecked(_) => {
            ExecError::Invalid("a question filter or time bound does not fit the metric".into())
        }
        e => ExecError::Eval(e),
    };
    let mut prepared = HashMap::new();
    for n in &nodes {
        timer.check(limits.deadline_ms)?;
        let p = match &n.body {
            PlanBody::Base(_) => prepare(&def2, &n.metric),
            PlanBody::Derived(_) => prepare_derived(def, &n.metric),
        }
        .map_err(not_fit)?;
        prepared.insert(n.metric.as_str(), p);
    }
    let mut after = HashMap::new();
    for n in &nodes {
        if semi_additive(def, &n.metric).is_some() {
            after.insert(
                n.metric.as_str(),
                prepare(&def3, &n.metric).map_err(not_fit)?,
            );
        }
    }

    let now = k.snapshot_now();
    let snapshot = match ctx.snapshot {
        Some(s) if s > now => {
            return Err(ExecError::Invalid(
                "the snapshot is later than the database".into(),
            ))
        }
        Some(s) => s,
        None => now,
    };
    if let Some((koid, version)) = ctx.ontology {
        stored_as(k, tenant, def, koid, version, snapshot)?;
    }
    let mut r = Reader {
        k,
        subject,
        tenant,
        snapshot,
        limits,
        timer,
        read: 0,
        bytes: 0,
        peak: 0,
        targets: HashMap::new(),
        examined: 0,
    };

    // rate tables every part reads, read once
    let mut rate_tables: BTreeMap<String, Vec<PropertyMap>> = BTreeMap::new();
    // each rate row's object and version, in table order, for the provenance
    let mut rate_ids: BTreeMap<String, Vec<(KOID, u64)>> = BTreeMap::new();
    for n in &nodes {
        let PlanBody::Base(base) = &n.body else {
            continue;
        };
        for class in base.rates.keys() {
            if rate_tables.contains_key(class) {
                continue;
            }
            let mut rows = Vec::new();
            let mut ids = Vec::new();
            for c in base.containers.get(class).into_iter().flatten() {
                let mut walk = Walk::default();
                while let Some(page) = r.page(base, c, &mut walk)? {
                    for held in page {
                        r.hold(props_size(&held.props))?;
                        ids.push(held.id);
                        rows.push(held.props);
                    }
                }
            }
            rate_tables.insert(class.clone(), rows);
            rate_ids.insert(class.clone(), ids);
        }
    }
    let env = EvalEnv {
        zones,
        rate_tables: Some(&rate_tables),
        ..Default::default()
    };
    let mut x = Exec {
        r,
        env: &env,
        prepared: &prepared,
        after: &after,
        def,
        zones,
        limits,
        groups: 0,
        max_group_rows: 0,
        rate_lookups: 0,
        rates_used: Default::default(),
    };
    let answer = x.node(plan)?;
    let usage = Usage {
        rows_read: x.r.read,
        bytes: x.r.peak,
        groups: x.groups,
        max_group_rows: x.max_group_rows,
        rate_lookups: x.rate_lookups,
    };
    let ungrouped =
        plan.group_by.is_empty() && plan.time.as_ref().and_then(|w| w.grain.as_ref()).is_none();
    let mut groups: Vec<GroupResult> = answer
        .into_values()
        .filter(|g| ungrouped || g.facts > 0)
        .collect();
    groups.sort_by(|a, b| key_order(&a.key, &b.key));
    let mut metrics: Vec<(String, String)> = nodes
        .iter()
        .map(|n| (n.metric.clone(), n.digest.clone()))
        .collect();
    metrics.sort();
    metrics.dedup();
    let mut rate_rows: Vec<(String, KOID, u64)> = x
        .rates_used
        .iter()
        .filter_map(|(table, i)| {
            let (koid, version) = rate_ids.get(table)?.get(*i)?;
            Some((table.clone(), *koid, *version))
        })
        .collect();
    rate_rows.sort();
    Ok(Answer {
        groups,
        usage,
        provenance: Provenance {
            ontology: ctx.ontology,
            metrics,
            snapshot,
            tz_database: zones.map(|z| z.version().to_string()),
            rate_rows,
        },
    })
}

type Key = Vec<(bool, Vec<u8>)>;

/// One plan run: the reader every part shares, and what each part was prepared as.
struct Exec<'a> {
    r: Reader<'a>,
    env: &'a EvalEnv<'a>,
    prepared: &'a HashMap<&'a str, Prepared<'a>>,
    /// Each semi-additive metric's question filters, run on the rows it picks.
    after: &'a HashMap<&'a str, Prepared<'a>>,
    def: &'a OntologyDef,
    zones: Option<&'a dyn TimeZones>,
    limits: &'a Limits,
    /// The most groups any one part formed.
    groups: usize,
    max_group_rows: usize,
    rate_lookups: usize,
    /// Rate rows any part used, by (table, index in the table).
    rates_used: std::collections::BTreeSet<(String, usize)>,
}

impl Exec<'_> {
    /// Every group of `plan` with facts (and the one group of an ungrouped question), by
    /// encoded key. A group's `rows` is the most rows any aggregate took a value from in it and
    /// its `facts` the most any aggregate counted.
    fn node(&mut self, plan: &MetricPlan) -> Result<BTreeMap<Key, GroupResult>, ExecError> {
        let prepared = &self.prepared[plan.metric.as_str()];
        let ungrouped =
            plan.group_by.is_empty() && plan.time.as_ref().and_then(|w| w.grain.as_ref()).is_none();
        let parts = match &plan.body {
            PlanBody::Base(base) => return self.base(plan, base),
            PlanBody::Derived(parts) => parts,
        };
        let mut answers = Vec::new();
        for p in parts {
            answers.push((p.metric.as_str(), self.node(p)?));
        }
        let mut keys: BTreeMap<Key, Vec<(String, Value)>> = BTreeMap::new();
        for (_, a) in &answers {
            for (order, g) in a {
                if g.facts > 0 || ungrouped {
                    if !keys.contains_key(order) {
                        if keys.len() >= self.limits.max_groups {
                            return Err(ExecError::Groups {
                                limit: self.limits.max_groups,
                            });
                        }
                        // the union's keys are held like a base grouping's
                        self.r.hold(order.iter().map(|(_, b)| b.len() + 1).sum())?;
                    }
                    keys.entry(order.clone()).or_insert_with(|| g.key.clone());
                }
            }
        }
        self.groups = self.groups.max(keys.len());
        let mut out = BTreeMap::new();
        for (order, key) in keys {
            self.r.timer.check(self.limits.deadline_ms)?;
            let mut values = HashMap::new();
            let (mut rows, mut facts) = (0, 0);
            let mut warnings = Vec::new();
            for (id, a) in &answers {
                // a part with no facts in this group takes its own on_empty
                let v = match a.get(&order) {
                    Some(g) if g.facts > 0 => {
                        rows = rows.max(g.rows);
                        facts = facts.max(g.facts);
                        warnings.extend(g.warnings.iter().cloned());
                        g.value.clone()
                    }
                    _ => self.prepared[id].on_empty(),
                };
                values.insert(id.to_string(), v);
            }
            let value = if facts == 0 {
                prepared.on_empty()
            } else {
                let (v, w) = prepared.combine(&values).map_err(ExecError::Eval)?;
                warnings.extend(w);
                v
            };
            self.r.hold(value.to_string().len())?;
            out.insert(
                order,
                GroupResult {
                    key,
                    value,
                    rows,
                    facts,
                    warnings: once_each(warnings),
                },
            );
        }
        Ok(out)
    }

    fn base(
        &mut self,
        plan: &MetricPlan,
        base: &BasePlan,
    ) -> Result<BTreeMap<Key, GroupResult>, ExecError> {
        if let Some((_, _, period, entity)) = semi_additive(self.def, &plan.metric) {
            return self.semi(plan, base, period, entity);
        }
        let all: &HashMap<&str, Prepared> = self.prepared;
        let prepared = &all[plan.metric.as_str()];
        // one evaluation state for the part's whole run: rates found for a filter serve the sum
        let mut session = prepared.session(self.env);
        let zones = self.zones;
        let limits = self.limits;
        let grain = plan.time.as_ref().and_then(|w| w.grain.as_deref());
        let time = prepared.time();
        let mut groups: BTreeMap<Key, (Vec<(String, Value)>, Vec<MetricRow>)> = BTreeMap::new();
        // rows are released once the part is evaluated; its group keys, its answer and the
        // join targets it cached stay held for the rest of the query
        let mut row_bytes = 0usize;
        for c in base.containers.get(&base.grain).into_iter().flatten() {
            let mut walk = Walk::default();
            while let Some(page) = self.r.page(base, c, &mut walk)? {
                for held in page {
                    let row = self.r.join(base, held)?;
                    // a row the question's filters or window drop is never grouped or held
                    if !session.keeps(&row).map_err(ExecError::Eval)? {
                        continue;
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
                        let date = is_date(self.def, prop);
                        let v = match bucket(stored, (class, prop), date, grain, zone, zones)
                            .map_err(ExecError::Eval)?
                        {
                            MetricValue::Null => Value::Null,
                            b => Value::Text(b.to_string()),
                        };
                        key.push(("time".to_string(), v));
                    }
                    // nulls sort last
                    let order: Key = key
                        .iter()
                        .map(|(_, v)| (matches!(v, Value::Null), encode_value(v)))
                        .collect();
                    if !groups.contains_key(&order) {
                        if groups.len() >= limits.max_groups {
                            return Err(ExecError::Groups {
                                limit: limits.max_groups,
                            });
                        }
                        self.r.hold(order.iter().map(|(_, b)| b.len() + 1).sum())?;
                        groups.insert(order.clone(), (key, Vec::new()));
                    }
                    let rows = &mut groups.get_mut(&order).expect("inserted above").1;
                    if rows.len() >= limits.max_rows_per_group {
                        return Err(ExecError::GroupRows {
                            limit: limits.max_rows_per_group,
                        });
                    }
                    let size: usize = row.iter().map(|(c, p)| c.len() + props_size(p)).sum();
                    self.r.hold(size)?;
                    row_bytes += size;
                    rows.push(row);
                    self.max_group_rows = self.max_group_rows.max(rows.len());
                }
            }
        }
        let ungrouped = plan.group_by.is_empty() && grain.is_none();
        if ungrouped && groups.is_empty() {
            groups.insert(Vec::new(), (Vec::new(), Vec::new()));
        }
        self.groups = self.groups.max(groups.len());
        let mut out = BTreeMap::new();
        for (order, (key, rows)) in groups {
            self.r.timer.check(limits.deadline_ms)?;
            let e = session.evaluate(&rows).map_err(ExecError::Eval)?;
            out.insert(
                order,
                GroupResult {
                    key,
                    value: e.value,
                    rows: e.contributed,
                    facts: e.counted,
                    warnings: once_each(e.warnings),
                },
            );
        }
        self.rate_lookups += session.rate_lookups();
        self.rates_used.extend(session.rates_used().iter().cloned());
        // the part's rows are no longer held once it is evaluated
        self.r.release(row_bytes);
        // each group's value is held with its key until the answer is returned
        let values: usize = out.values().map(|g| g.value.to_string().len()).sum();
        self.r.hold(values)?;
        Ok(out)
    }
}

impl Exec<'_> {
    /// A semi-additive metric over time: in each time bucket each entity stands for the one row
    /// `period` picks (the latest inside the bucket, or the latest up to its end), then the
    /// question's filters run on the picked rows, which group and aggregate as usual. The window
    /// selects whole buckets; rows before it still carry forward. Each row is read once.
    fn semi(
        &mut self,
        plan: &MetricPlan,
        base: &BasePlan,
        period: PeriodValue,
        entity: &SemanticRef,
    ) -> Result<BTreeMap<Key, GroupResult>, ExecError> {
        let prepared = &self.prepared[plan.metric.as_str()];
        let mut session = prepared.session(self.env);
        let mut picks = self.after[plan.metric.as_str()].session(self.env);
        let limits = self.limits;
        let window = plan.time.as_ref();
        let grain = window.and_then(|w| w.grain.as_deref()).ok_or_else(|| {
            ExecError::Invalid("a semi-additive question has no time grain".into())
        })?;
        let (tclass, tprop, zone) = prepared
            .time()
            .ok_or_else(|| ExecError::Invalid("the metric has no time".into()))?;
        let SemanticRef::Property {
            class: eclass,
            property: eprop,
        } = entity
        else {
            return Err(ExecError::Invalid(
                "the metric's entity is not a property".into(),
            ));
        };

        // every kept row once, with its entity and local day
        let mut rows: Vec<MetricRow> = Vec::new();
        let mut by_entity: BTreeMap<Vec<u8>, Vec<(i64, Option<Instant>, usize)>> = BTreeMap::new();
        let mut row_bytes = 0usize;
        for c in base.containers.get(&base.grain).into_iter().flatten() {
            let mut walk = Walk::default();
            while let Some(page) = self.r.page(base, c, &mut walk)? {
                for held in page {
                    let row = self.r.join(base, held)?;
                    if !session.keeps(&row).map_err(ExecError::Eval)? {
                        continue;
                    }
                    let e = match row.get(eclass).and_then(|p| p.get(eprop)) {
                        None | Some(Value::Null) => {
                            return Err(ExecError::SemiAdditiveEntity {
                                at: format!("{eclass}.{eprop}"),
                            })
                        }
                        Some(v) => encode_value(v),
                    };
                    let stored = row.get(tclass).and_then(|p| p.get(tprop));
                    let date = is_date(self.def, tprop);
                    let day = local_day(
                        stored.unwrap_or(&Value::Null),
                        (tclass, tprop),
                        date,
                        zone,
                        self.zones,
                    )
                    .map_err(ExecError::Eval)?;
                    // a row with no time belongs to no bucket
                    let Some((day, at)) = day else { continue };
                    let size: usize = row.iter().map(|(c, p)| c.len() + props_size(p)).sum();
                    self.r.hold(size)?;
                    row_bytes += size;
                    by_entity.entry(e).or_default().push((day, at, rows.len()));
                    rows.push(row);
                }
            }
        }

        // the buckets: from the first to the last holding any kept row, then the window's
        let first = by_entity.values().flatten().map(|(d, _, _)| *d).min();
        let last = by_entity.values().flatten().map(|(d, _, _)| *d).max();
        let bound = |b: Option<&String>| b.and_then(|b| parse_date(b));
        let (from, to) = (
            bound(window.and_then(|w| w.from.as_ref())),
            bound(window.and_then(|w| w.to.as_ref())),
        );
        // a carried balance also stands in the window's buckets after the last row
        let mut buckets = Vec::new();
        if let (Some(first), Some(last)) = (first, last) {
            let carried = |b: i64| period == PeriodValue::CarryForward && to.is_some_and(|t| b < t);
            let mut b = bucket_start(first, grain).map_err(ExecError::Eval)?;
            while b <= last || carried(b) {
                self.r.timer.check(limits.deadline_ms)?;
                if from.is_none_or(|f| b >= f) && to.is_none_or(|t| b < t) {
                    self.r.hold(std::mem::size_of::<i64>())?;
                    row_bytes += std::mem::size_of::<i64>();
                    buckets.push(b);
                }
                b = next_bucket(b, grain).map_err(ExecError::Eval)?;
            }
        }

        // per entity and bucket, the latest row on or before the bucket's end (and, last in
        // period, inside it); two rows at that latest time (a date's day, or one instant) are an error
        let mut groups: BTreeMap<Key, (Vec<(String, Value)>, Vec<MetricRow>)> = BTreeMap::new();
        let mut picked_bytes = 0usize;
        for mut days in by_entity.into_values() {
            days.sort_unstable();
            let mut next = 0;
            for &b in &buckets {
                self.r.timer.check(limits.deadline_ms)?;
                let end = next_bucket(b, grain).map_err(ExecError::Eval)?;
                while next < days.len() && days[next].0 < end {
                    next += 1;
                }
                let Some(&(day, at, i)) = next.checked_sub(1).map(|j| &days[j]) else {
                    continue;
                };
                if period == PeriodValue::LastInPeriod && day < b {
                    continue;
                }
                // a date ties on the day, an instant only on the same instant
                if next >= 2 && (days[next - 2].0, days[next - 2].1) == (day, at) {
                    return Err(ExecError::SemiAdditiveTie {
                        at: format!("{tclass}.{tprop}"),
                    });
                }
                let row = &rows[i];
                if !picks.keeps(row).map_err(ExecError::Eval)? {
                    continue;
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
                key.push((
                    "time".to_string(),
                    Value::Text(MetricValue::Date(b).to_string()),
                ));
                let order: Key = key
                    .iter()
                    .map(|(_, v)| (matches!(v, Value::Null), encode_value(v)))
                    .collect();
                if !groups.contains_key(&order) {
                    if groups.len() >= limits.max_groups {
                        return Err(ExecError::Groups {
                            limit: limits.max_groups,
                        });
                    }
                    self.r.hold(order.iter().map(|(_, b)| b.len() + 1).sum())?;
                    groups.insert(order.clone(), (key, Vec::new()));
                }
                let members = &mut groups.get_mut(&order).expect("inserted above").1;
                if members.len() >= limits.max_rows_per_group {
                    return Err(ExecError::GroupRows {
                        limit: limits.max_rows_per_group,
                    });
                }
                // a carried row stands in several buckets: each copy is held
                let size: usize = row.iter().map(|(c, p)| c.len() + props_size(p)).sum();
                self.r.hold(size)?;
                picked_bytes += size;
                members.push(row.clone());
                self.max_group_rows = self.max_group_rows.max(members.len());
            }
        }
        drop(rows);
        self.r.release(row_bytes);
        self.groups = self.groups.max(groups.len());
        let mut out = BTreeMap::new();
        for (order, (key, members)) in groups {
            self.r.timer.check(limits.deadline_ms)?;
            let e = session.evaluate(&members).map_err(ExecError::Eval)?;
            out.insert(
                order,
                GroupResult {
                    key,
                    value: e.value,
                    rows: e.contributed,
                    facts: e.counted,
                    warnings: once_each(e.warnings),
                },
            );
        }
        self.r.release(picked_bytes);
        let values: usize = out.values().map(|g| g.value.to_string().len()).sum();
        self.r.hold(values)?;
        Ok(out)
    }
}

/// `warnings` with each kind once, in first-seen order.
fn once_each(warnings: Vec<EvalWarning>) -> Vec<EvalWarning> {
    let mut out: Vec<EvalWarning> = Vec::new();
    for w in warnings {
        if !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

/// Type-index entries read from the store at a time: what is held past a limit is one page at
/// most.
const CHUNK: usize = 256;

/// Where a walk of one type index stands: the cursor after the last page, whether it ended, and
/// the bytes reserved for its page.
#[derive(Default)]
struct Walk {
    after: Option<Vec<u8>>,
    done: bool,
    reserved: usize,
}

/// The bytes a row's values take, as stored.
fn props_size(p: &PropertyMap) -> usize {
    p.iter().map(|(k, v)| k.len() + encode_value(v).len()).sum()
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

/// A row as read: its plan columns by canonical name and the edges of the joins followed.
#[derive(Clone)]
struct Held {
    /// The object the row came from and its version.
    id: (KOID, u64),
    props: PropertyMap,
    edges: Vec<(String, KOID)>,
}

/// Whether the time property `prop` is declared a Date (else it is read as a DateTime).
fn is_date(def: &OntologyDef, prop: &str) -> bool {
    def.property_defs
        .get(prop)
        .is_some_and(|p| p.value_type == "Date")
}

/// Times the deadline from the start of the query.
enum Timer<'a> {
    Clock(&'a dyn Clock, u64),
    Monotonic(std::time::Instant),
}

impl<'a> Timer<'a> {
    fn start(clock: Option<&'a dyn Clock>) -> Self {
        match clock {
            Some(c) => Timer::Clock(c, c.millis()),
            None => Timer::Monotonic(std::time::Instant::now()),
        }
    }

    fn check(&self, deadline_ms: Option<u64>) -> Result<(), ExecError> {
        let Some(limit_ms) = deadline_ms else {
            return Ok(());
        };
        if self.elapsed_ms() > limit_ms {
            return Err(ExecError::Deadline { limit_ms });
        }
        Ok(())
    }

    fn elapsed_ms(&self) -> u64 {
        match self {
            Timer::Clock(c, start) => c.millis().saturating_sub(*start),
            Timer::Monotonic(t) => u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// The limits of a lookup a query makes before its rows (the scope's ontology): it walks the
/// tenant's type indexes a page at a time with the deadline checked before each page, counts the
/// entries it examines (the tenant's own) against `max_index_entries`, and hands what is left to
/// the query.
pub struct IndexBudget<'a> {
    limits: Limits,
    timer: Timer<'a>,
    examined: usize,
}

impl<'a> IndexBudget<'a> {
    /// The budget of one query under `limits`, timed on `clock` (monotonic time when none).
    pub fn start(limits: &Limits, clock: Option<&'a dyn Clock>) -> Self {
        IndexBudget {
            limits: limits.clone(),
            timer: Timer::start(clock),
            examined: 0,
        }
    }

    /// The objects of type `ty` in `tenant` that `subject` may read, at snapshot `snap`. Only the
    /// tenant's own index entries are walked: another tenant's are never examined.
    pub fn scan_at(
        &mut self,
        k: &Kernel,
        subject: &Subject,
        ty: &str,
        tenant: Option<&str>,
        snap: u64,
    ) -> Result<Vec<KnowledgeObject>, ExecError> {
        // the entries examined would say whether the tenant exists and how much it holds: the
        // same rule as `admit` — a caller scoped to one tenant may not walk another's, and an
        // unscoped caller without the admin role (direct or inherited) may walk none named
        match (subject.tenant.as_deref(), tenant) {
            (Some(s), Some(t)) if s != t => {
                return Err(ExecError::Invalid("the tenant is not the caller's".into()))
            }
            (None, Some(_)) if !k.holds_admin(subject) => {
                return Err(ExecError::Invalid(
                    "a tenant is named for a caller scoped to none".into(),
                ))
            }
            _ => {}
        }
        let mut out = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            self.timer.check(self.limits.deadline_ms)?;
            let room = self.limits.max_index_entries.saturating_sub(self.examined);
            let page = k
                .tenant_type_koids_page(
                    tenant,
                    ty,
                    after.as_deref(),
                    CHUNK.min(room.saturating_add(1)),
                )
                .map_err(ExecError::Kernel)?;
            self.examined = self.examined.saturating_add(page.examined);
            if self.examined > self.limits.max_index_entries {
                return Err(ExecError::IndexEntries);
            }
            let Some(last) = page.last else {
                return Ok(out);
            };
            after = Some(last);
            let objects = k
                .scan_by_type_range_at(subject, ty, &page.koids, snap)
                .map_err(ExecError::Kernel)?;
            out.extend(
                objects
                    .into_iter()
                    .filter(|o| o.metadata.tenant.as_deref() == tenant),
            );
        }
    }

    /// The limits left for the query that follows: its deadline less the time spent, its cap on
    /// index entries less the entries examined. One query, one deadline and one cap.
    pub fn rest(&self) -> Limits {
        Limits {
            deadline_ms: self
                .limits
                .deadline_ms
                .map(|d| d.saturating_sub(self.timer.elapsed_ms())),
            max_index_entries: self.limits.max_index_entries.saturating_sub(self.examined),
            ..self.limits.clone()
        }
    }
}

/// Reads at one snapshot, charging rows read, bytes held and time against the limits.
struct Reader<'a> {
    k: &'a Kernel,
    subject: &'a Subject,
    tenant: Option<&'a str>,
    snapshot: u64,
    limits: &'a Limits,
    timer: Timer<'a>,
    read: usize,
    /// Bytes held now, and the most held at once.
    bytes: usize,
    peak: usize,
    /// Join targets already read, by class and object: each is read once per query.
    targets: HashMap<(String, KOID), Option<Held>>,
    /// The tenant's type-index entries examined, against `max_index_entries`.
    examined: usize,
}

impl Reader<'_> {
    fn charge(&mut self) -> Result<(), ExecError> {
        self.read = self.read.saturating_add(1);
        if self.read > self.limits.max_rows_read {
            return Err(ExecError::RowsRead {
                limit: self.limits.max_rows_read,
            });
        }
        Ok(())
    }

    /// Charge `n` more bytes held, before they are kept.
    fn hold(&mut self, n: usize) -> Result<(), ExecError> {
        self.bytes = self.bytes.saturating_add(n);
        self.peak = self.peak.max(self.bytes);
        if self.bytes > self.limits.max_bytes {
            return Err(ExecError::Bytes {
                limit: self.limits.max_bytes,
            });
        }
        Ok(())
    }

    /// `n` bytes are no longer held.
    fn release(&mut self, n: usize) {
        self.bytes = self.bytes.saturating_sub(n);
    }

    /// The readable rows of the next page of container `c`'s type index; none once it ends. The
    /// deadline is checked before each page, a full page is held for the whole walk, and a page
    /// that takes the entries examined past the server's cap refuses, saying nothing of how many.
    fn page(
        &mut self,
        base: &BasePlan,
        c: &str,
        walk: &mut Walk,
    ) -> Result<Option<Vec<Held>>, ExecError> {
        if walk.done {
            return Ok(None);
        }
        self.timer.check(self.limits.deadline_ms)?;
        if walk.reserved == 0 {
            // a full page and its cursor, whatever the page holds: the usage and byte budget never
            // follow the page's length
            walk.reserved = CHUNK * KOID_LEN + c.len() + 6 + KOID_LEN;
            self.hold(walk.reserved)?;
        }
        // one entry past the cap is enough to know it is passed
        let room = self.limits.max_index_entries.saturating_sub(self.examined);
        let page = self
            .k
            .tenant_type_koids_page(
                self.tenant,
                c,
                walk.after.as_deref(),
                CHUNK.min(room.saturating_add(1)),
            )
            .map_err(ExecError::Kernel)?;
        self.examined = self.examined.saturating_add(page.examined);
        if self.examined > self.limits.max_index_entries {
            return Err(ExecError::IndexEntries);
        }
        let Some(last) = page.last else {
            walk.done = true;
            self.release(walk.reserved);
            return Ok(None);
        };
        walk.after = Some(last);
        self.read_chunk(base, c, &page.koids).map(Some)
    }

    /// The readable rows of container `c` among `chunk`, in the caller's tenant. Only rows the
    /// caller is shown count, so a refusal says nothing of anyone else's.
    fn read_chunk(
        &mut self,
        base: &BasePlan,
        c: &str,
        chunk: &[KOID],
    ) -> Result<Vec<Held>, ExecError> {
        self.timer.check(self.limits.deadline_ms)?;
        let objects = self
            .k
            .scan_by_type_range_at(self.subject, c, chunk, self.snapshot)
            .map_err(ExecError::Kernel)?;
        let mut out = Vec::new();
        for ko in objects {
            if let Some(held) = self.columns(base, c, ko) {
                self.charge()?;
                out.push(held);
            }
        }
        Ok(out)
    }

    /// A grain row with every join the plan follows: none for an absent edge, the one target
    /// for one edge, an error for several.
    fn join(&mut self, base: &BasePlan, grain: Held) -> Result<MetricRow, ExecError> {
        let mut row = MetricRow::new();
        let mut edges: HashMap<&str, Vec<(String, KOID)>> = HashMap::new();
        edges.insert(base.grain.as_str(), grain.edges);
        row.insert(base.grain.clone(), grain.props);
        for j in &base.joins {
            let Some(from) = edges.get(j.from.as_str()) else {
                continue; // the class it joins from is absent: so is this one
            };
            let mut to: Vec<KOID> = from
                .iter()
                .filter(|(rel, _)| *rel == j.relationship)
                .map(|(_, t)| *t)
                .collect();
            to.sort();
            to.dedup();
            match to.as_slice() {
                [] => {}
                [t] => {
                    if let Some(held) = self.target(base, &j.to, *t)? {
                        row.insert(j.to.clone(), held.props);
                        edges.insert(j.to.as_str(), held.edges);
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
        Ok(row)
    }

    /// The one object of `class` an edge names, if the caller may read it.
    fn target(
        &mut self,
        base: &BasePlan,
        class: &str,
        koid: KOID,
    ) -> Result<Option<Held>, ExecError> {
        let key = (class.to_string(), koid);
        if let Some(hit) = self.targets.get(&key) {
            return Ok(hit.clone());
        }
        self.timer.check(self.limits.deadline_ms)?;
        let mut found = None;
        for c in base.containers.get(class).into_iter().flatten() {
            // the caller's tenant index first: another tenant's object and one that never existed
            // miss here alike, and neither is read
            if !self
                .k
                .tenant_type_contains(self.tenant, c, &koid)
                .map_err(ExecError::Kernel)?
            {
                continue;
            }
            let mut objects = self
                .k
                .scan_by_type_range_at(self.subject, c, &[koid], self.snapshot)
                .map_err(ExecError::Kernel)?;
            if let Some(ko) = objects.pop() {
                found = self.columns(base, c, ko);
                break;
            }
        }
        // only a row the caller is shown is charged: an edge into another tenant's object, or
        // to nothing, costs no budget (its lookup is paid for by the charged row that names it)
        if found.is_some() {
            self.charge()?;
        }
        let size = found.as_ref().map_or(0, held_size);
        self.hold(class.len() + 16 + size)?;
        self.targets.insert(key, found.clone());
        Ok(found)
    }

    /// The plan's columns of a row of container `c`, by canonical name, and its followed edges;
    /// none for another tenant's row.
    fn columns(&self, base: &BasePlan, c: &str, ko: KnowledgeObject) -> Option<Held> {
        if ko.metadata.tenant.as_deref() != self.tenant {
            return None;
        }
        let mut props = PropertyMap::new();
        for (canonical, stored) in base.columns.get(c).into_iter().flatten() {
            if let Some(v) = ko.properties.get(stored) {
                props.insert(canonical.clone(), v.clone());
            }
        }
        let edges = ko
            .relationships
            .into_iter()
            .filter(|e| {
                e.direction == Direction::Outbound
                    && base.joins.iter().any(|j| j.relationship == e.rel_type)
            })
            .map(|e| (e.rel_type, e.target))
            .collect();
        Some(Held {
            id: (ko.koid, ko.version),
            props,
            edges,
        })
    }
}

fn held_size(h: &Held) -> usize {
    props_size(&h.props) + h.edges.iter().map(|(r, _)| r.len() + 16).sum::<usize>()
}
