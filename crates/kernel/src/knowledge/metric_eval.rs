//! The metric evaluator: one group's rows in, one value out, of exactly the kind the checker gave
//! the metric (ADR-O-005). It is pure: no storage, no I/O, no authorization (the planner fetches
//! and authorizes the rows, PR 11). Only a metric that checked runs.
//!
//! - SQL three-valued logic: a filter or a `CASE` condition that is null does not hold;
//! - aggregates skip nulls, `COUNT` counts non-null values, an empty input gives null (count 0);
//! - arithmetic with a null is null; a zero divisor at runtime is null and a warning;
//! - decimals stay exact (see [`Decimal`]); integers never wrap; a float never leaves the finite
//!   range; anything that does not fit is [`EvalError::Overflow`];
//! - a stored value is read by its property's declared kind, and anything else is refused by
//!   class, property and kind, never by its value.

use crate::knowledge::decimal::{Decimal, DecimalError, DecimalSum};
use crate::knowledge::definitions::{MetricDef, OnEmpty, SemanticRef};
use crate::knowledge::diagnostics::Severity;
use crate::knowledge::kom::{PropertyMap, Value};
use crate::knowledge::metric::{AggFunc, ArithOp, CmpOp, Kind, Literal, MetricExpr, SemType};
use crate::knowledge::metric_check::typed;
use crate::knowledge::ontology::OntologyDef;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

/// One row a metric reads: each class's object, by class name. A missing class or property is
/// null.
pub type MetricRow = BTreeMap<String, PropertyMap>;

/// A point in time, UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant {
    pub secs: i64,
    pub nanos: u32,
}

/// A computed value.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricValue {
    Null,
    Bool(bool),
    Int(i64),
    Decimal(Decimal),
    /// Always finite; never -0.0.
    Float(f64),
    Text(String),
    /// Days since 1970-01-01.
    Date(i64),
    Timestamp(Instant),
}

/// Why a metric could not be computed. No variant carries a stored value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    /// The metric is missing or did not check; nothing ran.
    NotChecked(String),
    /// A reference to another metric: the planner inlines those (PR 11).
    MetricReference(String),
    /// A stored value is not its property's declared kind.
    Decode {
        class: String,
        property: String,
        kind: String,
    },
    /// A result does not fit its kind.
    Overflow,
    /// `COUNT DISTINCT` needs more memory than its budget.
    DistinctBudget,
    /// A time zone the zone database does not know.
    UnknownZone(String),
    /// A row's currency code is missing or is not three upper-case letters. Names the property,
    /// never the stored value.
    CurrencyCode {
        class: String,
        property: String,
        problem: &'static str,
    },
    /// A dated rate table has no single rate for `from` to `to` (of `rate_type`) in effect on
    /// `date`, the converted row's local date.
    RateOn {
        table: String,
        from: Box<str>,
        to: Box<str>,
        rate_type: Option<Box<str>>,
        date: String,
        problem: &'static str,
    },
    /// A rate table cannot convert `from` into `to`.
    Rates {
        table: String,
        from: String,
        to: String,
        problem: &'static str,
    },
}

// problems the stable codes are read from
const NO_CODE: &str = "an amount has no currency code";
const NO_RATE_TABLE: &str = "no rate table";
const NO_RATE: &str = "no rate for this pair";
const NO_RATE_ON: &str = "no rate in effect on that date";
const MANY_RATES: &str = "more than one rate for this pair";
const MANY_RATES_ON: &str = "more than one rate in effect on that date";

impl EvalError {
    /// A stable, lower-case code for the failure, as surfaces return it.
    pub fn code(&self) -> &'static str {
        match self {
            EvalError::NotChecked(_) => "invalid_question",
            EvalError::MetricReference(_) => "internal",
            EvalError::Decode { .. } => "stored_value_invalid",
            EvalError::Overflow => "overflow",
            EvalError::DistinctBudget => "evidence_insufficient",
            EvalError::UnknownZone(_) => "unknown_time_zone",
            EvalError::CurrencyCode { problem, .. } if *problem == NO_CODE => {
                "currency_code_missing"
            }
            EvalError::CurrencyCode { .. } => "currency_code_invalid",
            EvalError::RateOn { problem, .. } | EvalError::Rates { problem, .. } => {
                match *problem {
                    NO_RATE_TABLE | NO_RATE | NO_RATE_ON => "rate_missing",
                    MANY_RATES | MANY_RATES_ON => "rate_ambiguous",
                    _ => "rate_unusable",
                }
            }
        }
    }
}

impl std::fmt::Display for EvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvalError::NotChecked(id) => write!(f, "metric {id} is missing or did not check"),
            EvalError::MetricReference(id) => {
                write!(f, "metric reference {id} must be planned first")
            }
            EvalError::Decode {
                class,
                property,
                kind,
            } => write!(f, "{class}.{property} holds a value that is not {kind}"),
            EvalError::Overflow => f.write_str("a result does not fit its type"),
            EvalError::DistinctBudget => f.write_str("count distinct is past its memory budget"),
            EvalError::UnknownZone(z) => write!(f, "unknown time zone {z}"),
            EvalError::RateOn {
                table,
                from,
                to,
                rate_type,
                date,
                problem,
            } => {
                let kind = rate_type
                    .as_deref()
                    .map(|k| format!(" {k}"))
                    .unwrap_or_default();
                write!(
                    f,
                    "rate table {table} cannot convert {from} to {to}{kind} {date}: {problem}"
                )
            }
            EvalError::CurrencyCode {
                class,
                property,
                problem,
            } => write!(f, "{class}.{property}: {problem}"),
            EvalError::Rates {
                table,
                from,
                to,
                problem,
            } => write!(
                f,
                "rate table {table} cannot convert {from} to {to}: {problem}"
            ),
        }
    }
}

impl std::error::Error for EvalError {}

/// Something computed but worth saying.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalWarning {
    /// A divisor was zero; that value is null.
    DivisionByZero,
}

/// The offset of a named time zone at an instant. The kernel knows `UTC` and `±HH:MM` itself;
/// the runtime supplies a bundled zone database for `Area/Location` names.
pub trait TimeZones {
    /// Seconds east of UTC in `zone` at `utc_secs`, or `None` for a zone it does not know.
    fn offset_at(&self, zone: &str, utc_secs: i64) -> Option<i32>;
    /// The zone database's version, for the record.
    fn version(&self) -> &str;
}

/// What an evaluation may use.
pub struct EvalEnv<'a> {
    pub zones: Option<&'a dyn TimeZones>,
    /// Rate-table rows by class name, for `convert_currency`.
    pub rate_tables: Option<&'a BTreeMap<String, Vec<PropertyMap>>>,
    /// The most memory one `COUNT DISTINCT` may hold.
    pub distinct_budget_bytes: usize,
}

impl Default for EvalEnv<'_> {
    fn default() -> Self {
        EvalEnv {
            zones: None,
            rate_tables: None,
            distinct_budget_bytes: 64 << 20,
        }
    }
}

/// A metric's value for one group.
#[derive(Clone, Debug, PartialEq)]
pub struct Evaluated {
    pub value: MetricValue,
    /// The type the checker gave the metric; `value` is of its kind (or null).
    pub ty: SemType,
    pub warnings: Vec<EvalWarning>,
    /// The most rows any one aggregate counted (after its own filter, nulls included): a group
    /// no aggregate counts a row in has no facts.
    pub counted: usize,
    /// The most rows any one aggregate took a value from: a row whose argument is null is
    /// counted above but gave nothing, so SUM's rows leave it out while COUNT's keep its peers.
    pub contributed: usize,
}

/// Compute metric `id` of `def` over one group's `rows`.
pub fn evaluate(
    def: &OntologyDef,
    id: &str,
    rows: &[MetricRow],
    env: &EvalEnv,
) -> Result<Evaluated, EvalError> {
    prepare(def, id)?.evaluate(rows, env)
}

/// A metric that passed every check, ready to evaluate group after group.
pub struct Prepared<'d> {
    metric: &'d MetricDef,
    ty: SemType,
    types: HashMap<usize, SemType>,
}

/// Check metric `id` once: it must exist, have no error in any ontology check (the type checker
/// and validation alike) and refer to no other metric.
pub fn prepare<'d>(def: &'d OntologyDef, id: &str) -> Result<Prepared<'d>, EvalError> {
    let refused = || EvalError::NotChecked(id.to_string());
    let i = def
        .metrics
        .iter()
        .position(|m| m.id == id)
        .ok_or_else(refused)?;
    let rejected = def.diagnostics().iter().any(|d| {
        d.section() == "metrics" && d.element() == Some(i) && d.severity() == Severity::Error
    });
    if rejected {
        return Err(refused());
    }
    let (metric, ty, types) = typed(def, id).ok_or_else(refused)?;
    if let Some(r) = std::iter::once(&metric.expression)
        .chain(&metric.filters)
        .find_map(first_reference)
    {
        return Err(EvalError::MetricReference(r.to_string()));
    }
    Ok(Prepared { metric, ty, types })
}

/// Check derived metric `id` once, like [`prepare`], for [`Prepared::combine`]: its parts are
/// computed by the caller.
pub fn prepare_derived<'d>(def: &'d OntologyDef, id: &str) -> Result<Prepared<'d>, EvalError> {
    let refused = || EvalError::NotChecked(id.to_string());
    let i = def
        .metrics
        .iter()
        .position(|m| m.id == id)
        .ok_or_else(refused)?;
    let rejected = def.diagnostics().iter().any(|d| {
        d.section() == "metrics" && d.element() == Some(i) && d.severity() == Severity::Error
    });
    if rejected {
        return Err(refused());
    }
    let (metric, ty, types) = typed(def, id).ok_or_else(refused)?;
    Ok(Prepared { metric, ty, types })
}

impl Prepared<'_> {
    fn ev<'e>(&'e self, env: &'e EvalEnv<'e>) -> Ev<'e> {
        let m = self.metric;
        Ev {
            types: &self.types,
            env,
            zone: m.time.as_ref().map(|t| t.timezone.as_str()),
            time: m.time.as_ref().and_then(|t| match &t.time {
                SemanticRef::Property { class, property } => {
                    Some((class.as_str(), property.as_str()))
                }
                _ => None,
            }),
            rates: HashMap::new(),
            shapes: HashMap::new(),
            warnings: Vec::new(),
            counted: 0,
            contributed: 0,
            lookups: 0,
            used: Default::default(),
        }
    }

    /// `(class, property, zone)` of the metric's time, when it has one.
    pub fn time(&self) -> Option<(&str, &str, &str)> {
        let t = self.metric.time.as_ref()?;
        match &t.time {
            SemanticRef::Property { class, property } => {
                Some((class.as_str(), property.as_str(), t.timezone.as_str()))
            }
            _ => None,
        }
    }

    /// The value of a group with no facts: the metric's declared `on_empty`.
    pub fn on_empty(&self) -> MetricValue {
        match self.metric.on_empty {
            Some(OnEmpty::Zero) => zero(&self.ty.kind),
            _ => MetricValue::Null,
        }
    }

    /// A derived metric's value from its parts' values for one group, by metric id.
    pub fn combine(
        &self,
        parts: &HashMap<String, MetricValue>,
    ) -> Result<(MetricValue, Vec<EvalWarning>), EvalError> {
        let env = EvalEnv::default();
        let mut ev = self.ev(&env);
        let v = ev.eval(&self.metric.expression, Scope::Parts(parts))?;
        Ok((conform(v, &self.ty.kind)?, ev.warnings))
    }

    /// One query's evaluation of this metric: its rate cache lasts across every row and group
    /// the session sees.
    pub fn session<'e>(&'e self, env: &'e EvalEnv<'e>) -> Session<'e> {
        Session {
            metric: self.metric,
            ty: &self.ty,
            ev: self.ev(env),
        }
    }

    /// Whether `row` passes every filter of the metric: a row that does not is never counted,
    /// so a caller may drop it before grouping.
    pub fn keeps(&self, row: &MetricRow, env: &EvalEnv) -> Result<bool, EvalError> {
        self.session(env).keeps(row)
    }

    /// The metric's value for one group's `rows`.
    pub fn evaluate(&self, rows: &[MetricRow], env: &EvalEnv) -> Result<Evaluated, EvalError> {
        self.session(env).evaluate(rows)
    }
}

/// A metric evaluated over one query: rates looked up once serve every later row and group.
pub struct Session<'e> {
    metric: &'e MetricDef,
    ty: &'e SemType,
    ev: Ev<'e>,
}

impl Session<'_> {
    /// Whether `row` passes every filter of the metric.
    pub fn keeps(&mut self, row: &MetricRow) -> Result<bool, EvalError> {
        for f in &self.metric.filters {
            if self.ev.eval(f, Scope::Row(row))? != MetricValue::Bool(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The metric's value for one group's `rows`; counts and warnings are this group's own.
    pub fn evaluate(&mut self, rows: &[MetricRow]) -> Result<Evaluated, EvalError> {
        let m = self.metric;
        let ev = &mut self.ev;
        ev.counted = 0;
        ev.contributed = 0;
        // shortcut: warnings raised by keeps() on rows it dropped are cleared here; a row that
        // passes is evaluated again below, so only dropped rows lose theirs. Keep them if a
        // filter-only warning ever matters
        ev.warnings.clear();
        let mut kept: Vec<&MetricRow> = Vec::with_capacity(rows.len());
        for r in rows {
            // the first filter that fails decides: a later one is never evaluated on the row
            let mut keep = true;
            for f in &m.filters {
                if ev.eval(f, Scope::Row(r))? != MetricValue::Bool(true) {
                    keep = false;
                    break;
                }
            }
            if keep {
                kept.push(r);
            }
        }
        // on_empty is declared (validation requires it) and decides an empty group
        let value = if kept.is_empty() {
            match m.on_empty {
                Some(OnEmpty::Zero) => zero(&self.ty.kind),
                _ => MetricValue::Null,
            }
        } else {
            let v = ev.eval(&m.expression, Scope::Group(&kept))?;
            conform(v, &self.ty.kind)?
        };
        Ok(Evaluated {
            value,
            ty: self.ty.clone(),
            warnings: std::mem::take(&mut ev.warnings),
            counted: ev.counted,
            contributed: ev.contributed,
        })
    }

    /// Times a rate table was searched (a cached rate is not searched again).
    pub fn rate_lookups(&self) -> usize {
        self.ev.lookups
    }

    /// Every rate row this session used, by (table, index in the table), filters included.
    pub fn rates_used(&self) -> &std::collections::BTreeSet<(String, usize)> {
        &self.ev.used
    }
}

/// The ISO 4217 code a row holds in `class.property`, for an amount in a per-row currency.
fn row_code(at: Scope, class: String, property: String) -> Result<String, EvalError> {
    let fail = |problem| EvalError::CurrencyCode {
        class: class.clone(),
        property: property.clone(),
        problem,
    };
    let Scope::Row(r) = at else {
        return Err(EvalError::NotChecked(
            "a property outside an aggregate".into(),
        ));
    };
    match r.get(&class).and_then(|p| p.get(&property)) {
        None | Some(Value::Null) => Err(fail(NO_CODE)),
        Some(Value::Text(c)) if c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()) => {
            Ok(c.clone())
        }
        Some(_) => Err(fail("a currency code that is not three upper-case letters")),
    }
}

/// table, from, to, rate type, and the row's local day for a dated table.
type RateKey = (String, String, String, Option<String>, Option<i64>);

/// What a rate table holds, found once per evaluation.
#[derive(Clone, Copy)]
struct Shape {
    dated: bool,
    /// Some bound is an instant, so a rate can change inside a day.
    instant: bool,
}

fn shape(rows: &[PropertyMap]) -> Result<Shape, &'static str> {
    let dated = |p: &PropertyMap| !matches!(p.get("effective_from"), None | Some(Value::Null));
    let is_dated = rows.iter().any(dated);
    if is_dated && !rows.iter().all(dated) {
        return Err("a table that mixes dated and undated rows");
    }
    let instant = rows.iter().any(|p| {
        ["effective_from", "effective_to"]
            .iter()
            .any(|k| matches!(bound(p.get(*k)), Some(Bound::Instant(_))))
    });
    Ok(Shape {
        dated: is_dated,
        instant,
    })
}

/// An end of a rate's interval: a date (read in the metric's zone) or an instant.
enum Bound {
    Day(i64),
    Instant(i64),
}

/// When a converted row happened: its local day, and its instant when it has one.
#[derive(Clone, Copy)]
struct When {
    day: i64,
    secs: Option<i64>,
}

impl When {
    /// At or after `b`; `None` when a date-only row meets an instant bound, which has no answer.
    fn at_or_after(&self, b: &Bound) -> Option<bool> {
        match b {
            Bound::Day(d) => Some(self.day >= *d),
            Bound::Instant(s) => self.secs.map(|t| t >= *s),
        }
    }
}

/// A rate bound as stored: `YYYY-MM-DD` text is a date, RFC 3339 text an instant.
fn bound(v: Option<&Value>) -> Option<Bound> {
    let Some(Value::Text(t)) = v else {
        return None;
    };
    if let Some(d) = parse_date(t) {
        return Some(Bound::Day(d));
    }
    match decode(&Value::Text(t.clone()), &Kind::Timestamp)? {
        MetricValue::Timestamp(i) => Some(Bound::Instant(i.secs)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Scope<'r> {
    Row(&'r MetricRow),
    Group(&'r [&'r MetricRow]),
    /// A derived metric's parts, by id, already computed for one group.
    Parts(&'r HashMap<String, MetricValue>),
}

struct Ev<'e> {
    types: &'e HashMap<usize, SemType>,
    env: &'e EvalEnv<'e>,
    /// The metric's time zone, for `time_bucket` and dated rates.
    zone: Option<&'e str>,
    /// `(class, property)` of the metric's time, for a dated rate.
    time: Option<(&'e str, &'e str)>,
    /// Rates already looked up, by (table, from, to, rate type, local day of a dated rate).
    /// The rate and the index of the row it came from, so a cached rate still names its row.
    rates: HashMap<RateKey, (Decimal, usize)>,
    /// Rate rows used so far, by (table, index in the table).
    used: std::collections::BTreeSet<(String, usize)>,
    shapes: HashMap<String, Shape>,
    warnings: Vec<EvalWarning>,
    /// The most rows one aggregate has counted so far.
    counted: usize,
    /// The most rows one aggregate has taken a value from so far.
    contributed: usize,
    /// Rate-table searches (cache misses).
    lookups: usize,
}

impl Ev<'_> {
    fn ty(&self, e: &MetricExpr) -> Result<SemType, EvalError> {
        self.types
            .get(&(e as *const MetricExpr as usize))
            .cloned()
            .ok_or_else(|| EvalError::NotChecked("an expression node".into()))
    }

    fn eval(&mut self, e: &MetricExpr, at: Scope) -> Result<MetricValue, EvalError> {
        if let MetricExpr::Metric(id) = e {
            let Scope::Parts(parts) = at else {
                return Err(EvalError::MetricReference(id.clone()));
            };
            let v = parts
                .get(id)
                .cloned()
                .ok_or_else(|| EvalError::MetricReference(id.clone()))?;
            return conform(v, &self.ty(e)?.kind);
        }
        let ty = self.ty(e)?;
        let v = match e {
            MetricExpr::Property { class, property } => {
                let Scope::Row(r) = at else {
                    return Err(EvalError::NotChecked(
                        "a property outside an aggregate".into(),
                    ));
                };
                let stored = r
                    .get(class)
                    .and_then(|p| p.get(property))
                    .unwrap_or(&Value::Null);
                decode(stored, &ty.kind).ok_or_else(|| EvalError::Decode {
                    class: class.clone(),
                    property: property.clone(),
                    kind: kind_name(&ty.kind),
                })?
            }
            MetricExpr::Literal { value, .. } => literal(value)?,
            MetricExpr::Arith { op, left, right } => {
                let (l, r) = (self.eval(left, at)?, self.eval(right, at)?);
                self.arith(*op, l, r, &ty.kind)?
            }
            MetricExpr::Compare { op, left, right } => {
                let (l, r) = (self.eval(left, at)?, self.eval(right, at)?);
                match compare(&l, &r) {
                    None => MetricValue::Null,
                    Some(o) => MetricValue::Bool(match op {
                        CmpOp::Eq => o == Ordering::Equal,
                        CmpOp::Ne => o != Ordering::Equal,
                        CmpOp::Lt => o == Ordering::Less,
                        CmpOp::Le => o != Ordering::Greater,
                        CmpOp::Gt => o == Ordering::Greater,
                        CmpOp::Ge => o != Ordering::Less,
                    }),
                }
            }
            MetricExpr::And(args) | MetricExpr::Or(args) => {
                let (decisive, other) = match e {
                    MetricExpr::And(_) => (false, true),
                    _ => (true, false),
                };
                let mut unknown = false;
                let mut decided = false;
                for a in args {
                    match self.eval(a, at)? {
                        MetricValue::Bool(b) if b == decisive => decided = true,
                        MetricValue::Bool(_) => {}
                        _ => unknown = true,
                    }
                }
                if decided {
                    MetricValue::Bool(decisive)
                } else if unknown {
                    MetricValue::Null
                } else {
                    MetricValue::Bool(other)
                }
            }
            MetricExpr::Not(a) => match self.eval(a, at)? {
                MetricValue::Bool(b) => MetricValue::Bool(!b),
                _ => MetricValue::Null,
            },
            MetricExpr::If {
                cond,
                then,
                otherwise,
            } => {
                // a CASE evaluates only the branch it takes
                if self.eval(cond, at)? == MetricValue::Bool(true) {
                    self.eval(then, at)?
                } else {
                    self.eval(otherwise, at)?
                }
            }
            MetricExpr::Agg { func, arg, filter } => {
                let Scope::Group(rows) = at else {
                    return Err(EvalError::NotChecked(
                        "an aggregate inside an aggregate".into(),
                    ));
                };
                self.aggregate(*func, arg, filter.as_deref(), rows, &ty.kind)?
            }
            MetricExpr::Call { function, args } => self.call(function, args, at, &ty.kind)?,
            MetricExpr::Metric(_) => unreachable!("refused above"),
        };
        conform(v, &ty.kind)
    }

    fn arith(
        &mut self,
        op: ArithOp,
        l: MetricValue,
        r: MetricValue,
        kind: &Kind,
    ) -> Result<MetricValue, EvalError> {
        if l == MetricValue::Null || r == MetricValue::Null {
            return Ok(MetricValue::Null);
        }
        Ok(match kind {
            Kind::Float => {
                let (MetricValue::Float(a), MetricValue::Float(b)) = (&l, &r) else {
                    return Err(EvalError::NotChecked("float arithmetic".into()));
                };
                if op == ArithOp::Div && *b == 0.0 {
                    self.warnings.push(EvalWarning::DivisionByZero);
                    return Ok(MetricValue::Null);
                }
                float(match op {
                    ArithOp::Add => a + b,
                    ArithOp::Sub => a - b,
                    ArithOp::Mul => a * b,
                    ArithOp::Div => a / b,
                })?
            }
            Kind::Int => {
                let (MetricValue::Int(a), MetricValue::Int(b)) = (&l, &r) else {
                    return Err(EvalError::NotChecked("integer arithmetic".into()));
                };
                MetricValue::Int(
                    match op {
                        ArithOp::Add => a.checked_add(*b),
                        ArithOp::Sub => a.checked_sub(*b),
                        ArithOp::Mul => a.checked_mul(*b),
                        ArithOp::Div => None,
                    }
                    .ok_or(EvalError::Overflow)?,
                )
            }
            Kind::Decimal { scale, .. } => {
                let (Some(a), Some(b)) = (exact(&l), exact(&r)) else {
                    return Err(EvalError::NotChecked("decimal arithmetic".into()));
                };
                if op == ArithOp::Div && b.is_zero() {
                    self.warnings.push(EvalWarning::DivisionByZero);
                    return Ok(MetricValue::Null);
                }
                MetricValue::Decimal(
                    match op {
                        ArithOp::Add => a.add(&b),
                        ArithOp::Sub => a.sub(&b),
                        ArithOp::Mul => a.mul(&b),
                        ArithOp::Div => a.div(&b, *scale),
                    }
                    .map_err(overflow)?,
                )
            }
            _ => MetricValue::Null,
        })
    }

    fn aggregate(
        &mut self,
        func: AggFunc,
        arg: &MetricExpr,
        filter: Option<&MetricExpr>,
        rows: &[&MetricRow],
        kind: &Kind,
    ) -> Result<MetricValue, EvalError> {
        // every aggregate folds as it reads: COUNT DISTINCT moves a new value into its set (the
        // budget stops the scan), MIN/MAX keep the best so far, exact sums keep a running total;
        // only a float sum keeps its terms, as bare f64s, for an order-free result
        let mut n = 0usize;
        let mut passed = 0usize;
        let mut distinct = Distinct::default();
        let mut best: Option<MetricValue> = None;
        let mut int = 0i128;
        let mut exact_sum = DecimalSum::default();
        let mut floats: Vec<f64> = Vec::new();
        let float_sum = matches!(kind, Kind::Float);
        let int_sum = func == AggFunc::Sum && *kind == Kind::Int;
        for r in rows {
            if let Some(f) = filter {
                if self.eval(f, Scope::Row(r))? != MetricValue::Bool(true) {
                    continue;
                }
            }
            passed += 1;
            self.counted = self.counted.max(passed);
            let v = match self.eval(arg, Scope::Row(r))? {
                MetricValue::Null => continue,
                v => v,
            };
            n += 1;
            self.contributed = self.contributed.max(n);
            match func {
                AggFunc::Count => {}
                AggFunc::CountDistinct => distinct.add(v, self.env.distinct_budget_bytes)?,
                AggFunc::Min | AggFunc::Max => match &best {
                    None => best = Some(v),
                    Some(b) => {
                        let o = compare(&v, b).ok_or_else(|| {
                            EvalError::NotChecked("min or max over mixed kinds".into())
                        })?;
                        // a tie keeps the first value read
                        if (func == AggFunc::Min && o == Ordering::Less)
                            || (func == AggFunc::Max && o == Ordering::Greater)
                        {
                            best = Some(v);
                        }
                    }
                },
                AggFunc::Sum | AggFunc::Avg if float_sum => match v {
                    // shortcut: a float sum keeps 8 bytes a term so that sorting gives the same
                    // bits in any row order; an exact accumulator would make it a fold
                    MetricValue::Float(f) => floats.push(f),
                    _ => return Err(EvalError::NotChecked("a float sum".into())),
                },
                AggFunc::Sum | AggFunc::Avg if int_sum => match v {
                    // i128 holds any i64 sum a group can have; the i64 rule is for the total
                    MetricValue::Int(i) => int += i as i128,
                    _ => return Err(EvalError::NotChecked("an integer sum".into())),
                },
                AggFunc::Sum | AggFunc::Avg => exact_sum
                    .add(&exact(&v).ok_or_else(|| EvalError::NotChecked("a decimal sum".into()))?),
            }
        }
        match func {
            AggFunc::Count => return Ok(MetricValue::Int(n as i64)),
            AggFunc::CountDistinct => return Ok(MetricValue::Int(distinct.seen.len() as i64)),
            _ if n == 0 => return Ok(MetricValue::Null),
            AggFunc::Min | AggFunc::Max => return Ok(best.unwrap_or(MetricValue::Null)),
            _ => {}
        }
        if float_sum {
            // a fixed order and compensation: the same rows give the same bits
            floats.sort_by(f64::total_cmp);
            let s = neumaier(&floats);
            return float(if func == AggFunc::Avg {
                s / n as f64
            } else {
                s
            });
        }
        if int_sum {
            return i64::try_from(int)
                .map(MetricValue::Int)
                .map_err(|_| EvalError::Overflow);
        }
        let mut s = exact_sum.total().map_err(overflow)?;
        if func == AggFunc::Avg {
            let scale = match kind {
                Kind::Decimal { scale, .. } => *scale,
                _ => s.scale(),
            };
            s = s
                .div(&Decimal::from_i64(n as i64), scale)
                .map_err(overflow)?;
        }
        Ok(MetricValue::Decimal(s))
    }

    fn call(
        &mut self,
        function: &str,
        args: &[MetricExpr],
        at: Scope,
        kind: &Kind,
    ) -> Result<MetricValue, EvalError> {
        match (function, args) {
            ("cast", [x, _]) => {
                let v = self.eval(x, at)?;
                cast(v, kind)
            }
            (
                "time_bucket",
                [MetricExpr::Literal {
                    value: Literal::Text(grain),
                    ..
                }, x],
            ) => {
                let t = match self.eval(x, at)? {
                    MetricValue::Timestamp(t) => t,
                    // a date is already local: bucketed as it is, never shifted by a zone
                    MetricValue::Date(d) => return date_bucket(d, grain),
                    _ => return Ok(MetricValue::Null),
                };
                let zone = self
                    .zone
                    .ok_or_else(|| EvalError::NotChecked("time_bucket without a zone".into()))?;
                bucket_at(t, grain, zone, self.env.zones)
            }
            (
                "convert_currency",
                [amount, MetricExpr::Literal {
                    value: Literal::Text(to),
                    ..
                }, MetricExpr::Literal {
                    value: Literal::Text(table),
                    ..
                }, rest @ ..],
            ) => {
                let rate_type = match rest {
                    [] => None,
                    [MetricExpr::Literal {
                        value: Literal::Text(k),
                        ..
                    }] => Some(k.as_str()),
                    _ => return Err(EvalError::NotChecked("convert_currency".into())),
                };
                let t = self.ty(amount)?;
                let v = self.eval(amount, at)?;
                if v == MetricValue::Null {
                    return Ok(v);
                }
                let from = match (t.currency, t.currency_property) {
                    (Some(code), _) => code,
                    (None, Some((class, property))) => row_code(at, class, property)?,
                    (None, None) => {
                        return Err(EvalError::NotChecked(
                            "convert_currency of an untagged amount".into(),
                        ))
                    }
                };
                if from == *to {
                    return Ok(v);
                }
                let r = self.rate(table, &from, to, rate_type, at)?;
                match v {
                    MetricValue::Float(f) => float(f * r.to_f64()),
                    v => {
                        let a = exact(&v)
                            .ok_or_else(|| EvalError::NotChecked("convert_currency".into()))?;
                        // at the declared scale: the rate's own scale is data, not type
                        let scale = match kind {
                            Kind::Decimal { scale, .. } => *scale,
                            _ => return Err(EvalError::NotChecked("convert_currency".into())),
                        };
                        Ok(MetricValue::Decimal(a.mul_at(&r, scale).map_err(overflow)?))
                    }
                }
            }
            _ => Err(EvalError::NotChecked(function.to_string())),
        }
    }

    /// The converted row's time: the metric's time property, as a local day in its zone.
    fn row_time(&self, at: Scope) -> Option<When> {
        let (Scope::Row(r), Some((class, property))) = (at, self.time) else {
            return None;
        };
        let stored = r.get(class).and_then(|p| p.get(property))?;
        if let Value::Text(t) = stored {
            if let Some(day) = parse_date(t) {
                return Some(When { day, secs: None });
            }
        }
        let MetricValue::Timestamp(t) = decode(stored, &Kind::Timestamp)? else {
            return None;
        };
        let offset = offset_at(self.env.zones, self.zone?, t.secs).ok()?;
        Some(When {
            day: (t.secs + i64::from(offset)).div_euclid(86_400),
            secs: Some(t.secs),
        })
    }

    /// The one rate from `from` to `to` in `table` (R6): never an inverse, never through a
    /// third currency. A dated table gives the rate in effect on the converted row's local date
    /// (half-open `[effective_from, effective_to)`), of `rate_type` when one is named.
    fn rate(
        &mut self,
        table: &str,
        from: &str,
        to: &str,
        rate_type: Option<&str>,
        at: Scope,
    ) -> Result<Decimal, EvalError> {
        let fail = |problem| EvalError::Rates {
            table: table.to_string(),
            from: from.to_string(),
            to: to.to_string(),
            problem,
        };
        let rows = self
            .env
            .rate_tables
            .and_then(|t| t.get(table))
            .ok_or_else(|| fail(NO_RATE_TABLE))?;
        let shape = match self.shapes.get(table) {
            Some(s) => *s,
            None => {
                let s = shape(rows).map_err(fail)?;
                self.shapes.insert(table.to_string(), s);
                s
            }
        };
        let when = if shape.dated {
            Some(
                self.row_time(at)
                    .ok_or_else(|| fail("a row with no time to choose a dated rate by"))?,
            )
        } else {
            None
        };
        let key = (
            table.to_string(),
            from.to_string(),
            to.to_string(),
            rate_type.map(str::to_string),
            when.map(|w| w.day),
        );
        // shortcut: a table with instant bounds is searched per row, never cached (a key per
        // instant would grow with the rows); cache by the covering interval if that is ever slow
        let cached = !shape.instant;
        if let Some((r, i)) = self.rates.get(&key).filter(|_| cached) {
            self.used.insert((table.to_string(), *i));
            return Ok(*r);
        }
        self.lookups += 1;
        let text = |p: &PropertyMap, k: &str, want: &str| matches!(p.get(k), Some(Value::Text(t)) if t == want);
        let pair = |p: &&PropertyMap| {
            text(p, "from_currency", from)
                && text(p, "to_currency", to)
                && rate_type.is_none_or(|k| text(p, "rate_type", k))
        };
        let row = match when {
            None => {
                let mut found = rows.iter().filter(pair);
                let row = found.next().ok_or_else(|| fail(NO_RATE))?;
                if found.next().is_some() {
                    return Err(fail(MANY_RATES));
                }
                row
            }
            Some(w) => {
                let on = |problem| {
                    let (y, m, d) = civil_from_days(w.day);
                    EvalError::RateOn {
                        table: table.to_string(),
                        from: from.into(),
                        to: to.into(),
                        rate_type: rate_type.map(Box::from),
                        date: format!("{y:04}-{m:02}-{d:02}"),
                        problem,
                    }
                };
                let mut found = Vec::new();
                for p in rows.iter().filter(pair) {
                    let start = bound(p.get("effective_from")).ok_or_else(|| {
                        fail("a rate whose effective_from is not a date or a timestamp")
                    })?;
                    let end = match p.get("effective_to") {
                        None | Some(Value::Null) => None,
                        v => Some(bound(v).ok_or_else(|| {
                            fail("a rate whose effective_to is not a date or a timestamp")
                        })?),
                    };
                    let unplaceable =
                        || on("a date with no time against a rate bounded by an instant");
                    let started = w.at_or_after(&start).ok_or_else(unplaceable)?;
                    let ended = match &end {
                        Some(e) => w.at_or_after(e).ok_or_else(unplaceable)?,
                        None => false,
                    };
                    if started && !ended {
                        found.push(p);
                    }
                }
                match found.as_slice() {
                    [one] => *one,
                    [] => return Err(on(NO_RATE_ON)),
                    _ => return Err(on(MANY_RATES_ON)),
                }
            }
        };
        let r = match row.get("rate") {
            Some(Value::Int(i)) => Some(Decimal::from_i64(*i)),
            Some(Value::Float(f)) => Decimal::from_f64(*f).ok(),
            Some(Value::Text(t)) => Decimal::parse(t).ok(),
            _ => None,
        }
        .filter(|r| !r.is_zero() && !r.is_negative())
        .ok_or_else(|| fail("a rate that is not a positive number"))?;
        let index = rows
            .iter()
            .position(|p| std::ptr::eq(p, row))
            .expect("the row came from this table");
        self.used.insert((table.to_string(), index));
        if cached {
            self.rates.insert(key, (r, index));
        }
        Ok(r)
    }
}

/// The values COUNT DISTINCT has seen, by exact value (`1.5` and `1.50` are one), and the bytes
/// their texts hold; the table itself is counted from its capacity.
#[derive(Default)]
struct Distinct {
    seen: HashSet<DistinctKey>,
    text: usize,
}

#[derive(PartialEq, Eq, Hash)]
enum DistinctKey {
    Num(i128, u32),
    Float(u64),
    Text(String),
    Bool(bool),
    Day(i64),
    At(Instant),
}

impl Distinct {
    fn add(&mut self, v: MetricValue, budget: usize) -> Result<(), EvalError> {
        let key = match v {
            MetricValue::Int(i) => {
                let (m, s) = Decimal::from_i64(i).key();
                DistinctKey::Num(m, s)
            }
            MetricValue::Decimal(d) => {
                let (m, s) = d.key();
                DistinctKey::Num(m, s)
            }
            MetricValue::Float(f) => DistinctKey::Float(f.to_bits()),
            MetricValue::Text(t) => DistinctKey::Text(t),
            MetricValue::Bool(b) => DistinctKey::Bool(b),
            MetricValue::Date(d) => DistinctKey::Day(d),
            MetricValue::Timestamp(t) => DistinctKey::At(t),
            MetricValue::Null => return Ok(()),
        };
        if self.seen.contains(&key) {
            return Ok(());
        }
        let text = if let DistinctKey::Text(t) = &key {
            t.capacity()
        } else {
            0
        };
        // the table as allocated: a slot per 7/8 of capacity, each a key and a control byte;
        // a full table doubles on this insert, and the old one lives until the rehash ends
        let slots = |cap: usize| cap / 7 * 8 + 16;
        let cap = self.seen.capacity();
        let held = if self.seen.len() == cap {
            slots(cap) + slots(cap.max(2) * 2)
        } else {
            slots(cap)
        };
        if self.text + text + held * (std::mem::size_of::<DistinctKey>() + 1) > budget {
            return Err(EvalError::DistinctBudget);
        }
        self.text += text;
        self.seen.insert(key);
        Ok(())
    }
}

fn first_reference(e: &MetricExpr) -> Option<&str> {
    match e {
        MetricExpr::Metric(id) => Some(id),
        MetricExpr::Property { .. } | MetricExpr::Literal { .. } => None,
        MetricExpr::Arith { left, right, .. } | MetricExpr::Compare { left, right, .. } => {
            first_reference(left).or_else(|| first_reference(right))
        }
        MetricExpr::And(args) | MetricExpr::Or(args) | MetricExpr::Call { args, .. } => {
            args.iter().find_map(first_reference)
        }
        MetricExpr::Not(a) => first_reference(a),
        MetricExpr::If {
            cond,
            then,
            otherwise,
        } => first_reference(cond)
            .or_else(|| first_reference(then))
            .or_else(|| first_reference(otherwise)),
        MetricExpr::Agg { arg, filter, .. } => {
            first_reference(arg).or_else(|| filter.as_deref().and_then(first_reference))
        }
    }
}

fn overflow(_: DecimalError) -> EvalError {
    EvalError::Overflow
}

/// A finite float, with -0.0 read as 0.0.
fn float(f: f64) -> Result<MetricValue, EvalError> {
    if !f.is_finite() {
        return Err(EvalError::Overflow);
    }
    Ok(MetricValue::Float(if f == 0.0 { 0.0 } else { f }))
}

fn neumaier(xs: &[f64]) -> f64 {
    let (mut s, mut c) = (0.0f64, 0.0f64);
    for &x in xs {
        let t = s + x;
        c += if s.abs() >= x.abs() {
            (s - t) + x
        } else {
            (x - t) + s
        };
        s = t;
    }
    s + c
}

/// An Int or Decimal as an exact decimal.
fn exact(v: &MetricValue) -> Option<Decimal> {
    match v {
        MetricValue::Int(i) => Some(Decimal::from_i64(*i)),
        MetricValue::Decimal(d) => Some(*d),
        _ => None,
    }
}

fn zero(kind: &Kind) -> MetricValue {
    match kind {
        Kind::Int => MetricValue::Int(0),
        Kind::Decimal { scale, .. } => {
            MetricValue::Decimal(Decimal::ZERO.rescale(*scale).unwrap_or(Decimal::ZERO))
        }
        Kind::Float => MetricValue::Float(0.0),
        _ => MetricValue::Null,
    }
}

/// `v` as a value of `kind`: an Int or Decimal is rounded to a decimal kind's scale and checked
/// against its precision.
fn conform(v: MetricValue, kind: &Kind) -> Result<MetricValue, EvalError> {
    match (kind, &v) {
        (_, MetricValue::Null) => Ok(MetricValue::Null),
        (Kind::Decimal { precision, scale }, _) => match exact(&v) {
            Some(d) => Ok(MetricValue::Decimal(
                d.fit(*precision, *scale).map_err(overflow)?,
            )),
            None => Err(EvalError::NotChecked("a decimal of another kind".into())),
        },
        _ => Ok(v),
    }
}

fn kind_name(k: &Kind) -> String {
    match k {
        Kind::Int => "an integer".into(),
        Kind::Decimal { precision, scale } => format!("a decimal({precision},{scale})"),
        Kind::Float => "a float".into(),
        Kind::Text => "text".into(),
        Kind::Bool => "a boolean".into(),
        Kind::Date => "a date".into(),
        Kind::Timestamp => "a timestamp with an offset".into(),
        Kind::Null => "null".into(),
    }
}

/// A stored value as `kind`, or `None` when it is not one.
fn decode(v: &Value, kind: &Kind) -> Option<MetricValue> {
    Some(match (kind, v) {
        (_, Value::Null) => MetricValue::Null,
        (Kind::Int, Value::Int(i)) => MetricValue::Int(*i),
        (Kind::Decimal { precision, scale }, _) => {
            let d = match v {
                Value::Int(i) => Decimal::from_i64(*i),
                Value::Float(f) => Decimal::from_f64(*f).ok()?,
                Value::Text(t) => Decimal::parse(t).ok()?,
                _ => return None,
            };
            // more places than declared is not this kind; trailing zeros are the same value
            let exact = d.rescale(*scale).ok().filter(|r| *r == d)?;
            MetricValue::Decimal(exact.fit(*precision, *scale).ok()?)
        }
        (Kind::Float, Value::Float(f)) => float(*f).ok()?,
        // an integer is a float exactly up to 2^53
        (Kind::Float, Value::Int(i)) if i.unsigned_abs() <= 1 << 53 => float(*i as f64).ok()?,
        (Kind::Text, Value::Text(t)) => MetricValue::Text(t.clone()),
        (Kind::Bool, Value::Bool(b)) => MetricValue::Bool(*b),
        (Kind::Timestamp, Value::Text(t)) => MetricValue::Timestamp(parse_timestamp(t)?),
        (Kind::Date, Value::Text(t)) => MetricValue::Date(parse_date(t)?),
        _ => return None,
    })
}

fn literal(l: &Literal) -> Result<MetricValue, EvalError> {
    let bad = || EvalError::NotChecked("a literal".into());
    Ok(match l {
        Literal::Null => MetricValue::Null,
        Literal::Bool(b) => MetricValue::Bool(*b),
        Literal::Int(i) => MetricValue::Int(*i),
        Literal::Decimal(s) => MetricValue::Decimal(Decimal::parse(s).map_err(|_| bad())?),
        Literal::Text(t) => MetricValue::Text(t.clone()),
        Literal::Date(d) => MetricValue::Date(parse_date(d).ok_or_else(bad)?),
        Literal::Timestamp(t) => MetricValue::Timestamp(parse_timestamp(t).ok_or_else(bad)?),
    })
}

/// The order of two values of one kind; `None` when either is null.
fn compare(l: &MetricValue, r: &MetricValue) -> Option<Ordering> {
    use MetricValue as V;
    match (l, r) {
        (V::Null, _) | (_, V::Null) => None,
        (V::Float(a), V::Float(b)) => a.partial_cmp(b),
        (V::Text(a), V::Text(b)) => Some(a.cmp(b)),
        (V::Bool(a), V::Bool(b)) => Some(a.cmp(b)),
        (V::Date(a), V::Date(b)) => Some(a.cmp(b)),
        (V::Timestamp(a), V::Timestamp(b)) => Some(a.cmp(b)),
        _ => Some(exact(l)?.cmp(&exact(r)?)),
    }
}

fn cast(v: MetricValue, to: &Kind) -> Result<MetricValue, EvalError> {
    use MetricValue as V;
    // text that is not a plain decimal casts to null; a number that does not fit is an error
    let number = |v: &V| -> Result<Option<Decimal>, EvalError> {
        Ok(match v {
            V::Int(i) => Some(Decimal::from_i64(*i)),
            V::Decimal(d) => Some(*d),
            V::Float(f) => Some(Decimal::from_f64(*f).map_err(overflow)?),
            V::Text(t) => match Decimal::parse(t) {
                Ok(d) => Some(d),
                Err(DecimalError::Overflow) => return Err(EvalError::Overflow),
                Err(_) => None,
            },
            _ => None,
        })
    };
    if v == V::Null {
        return Ok(V::Null);
    }
    Ok(match to {
        Kind::Text => V::Text(v.to_string()),
        Kind::Int => match number(&v)? {
            Some(d) => V::Int(d.round_to_i64().map_err(overflow)?),
            None => V::Null,
        },
        Kind::Float => match (&v, number(&v)?) {
            (V::Float(f), _) => V::Float(*f),
            (_, Some(d)) => float(d.to_f64())?,
            _ => V::Null,
        },
        Kind::Decimal { precision, scale } => match number(&v)? {
            Some(d) => V::Decimal(d.fit(*precision, *scale).map_err(overflow)?),
            None => V::Null,
        },
        _ => V::Null,
    })
}

// ---- dates and times --------------------------------------------------------------------------

/// Seconds east of UTC in `zone` at `secs`: `UTC` and `±HH:MM` are read here, any other name
/// goes to the zone database, and one it does not know is an error (never UTC).
/// The start of the `grain` bucket holding a stored time, in `zone`; null for a null time. The
/// one rule `time_bucket` and a question's time grain share. `at` names the time property and
/// `date` says it is declared a Date (else a DateTime): a value that is not its declared kind is
/// `Decode`, never a null bucket.
pub fn bucket(
    stored: &Value,
    at: (&str, &str),
    date: bool,
    grain: &str,
    zone: &str,
    zones: Option<&dyn TimeZones>,
) -> Result<MetricValue, EvalError> {
    match local(stored, at, date)? {
        Some(Local::Date(d)) => date_bucket(d, grain),
        Some(Local::Instant(t)) => bucket_at(t, grain, zone, zones),
        None => Ok(MetricValue::Null),
    }
}

/// A stored time: a date (already local) or an instant.
enum Local {
    Date(i64),
    Instant(Instant),
}

/// A stored time read by its declared kind: none for null, `Decode` for anything else that is
/// not that kind (a leap second, an impossible offset, a date in a DateTime property).
fn local(
    stored: &Value,
    (class, property): (&str, &str),
    date: bool,
) -> Result<Option<Local>, EvalError> {
    if matches!(stored, Value::Null) {
        return Ok(None);
    }
    let kind = if date { Kind::Date } else { Kind::Timestamp };
    match decode(stored, &kind) {
        Some(MetricValue::Date(d)) => Ok(Some(Local::Date(d))),
        Some(MetricValue::Timestamp(t)) => Ok(Some(Local::Instant(t))),
        _ => Err(EvalError::Decode {
            class: class.to_string(),
            property: property.to_string(),
            kind: kind_name(&kind),
        }),
    }
}

/// The local day (days since 1970-01-01) of a stored time in `zone`, and the instant itself
/// (none for a date, which is its own day): the day buckets a row, the instant orders it.
pub fn local_day(
    stored: &Value,
    at: (&str, &str),
    date: bool,
    zone: &str,
    zones: Option<&dyn TimeZones>,
) -> Result<Option<(i64, Option<Instant>)>, EvalError> {
    Ok(match local(stored, at, date)? {
        Some(Local::Date(d)) => Some((d, None)),
        Some(Local::Instant(t)) => Some((
            (t.secs + i64::from(offset_at(zones, zone, t.secs)?)).div_euclid(86_400),
            Some(t),
        )),
        None => None,
    })
}

/// The first day of the `grain` (not `hour`) holding `day`.
pub fn bucket_start(day: i64, grain: &str) -> Result<i64, EvalError> {
    date_start(day, grain)
}

/// The first day of the bucket after the one starting on `start`.
pub fn next_bucket(start: i64, grain: &str) -> Result<i64, EvalError> {
    let (y, m, _) = civil_from_days(start);
    let months = |n: u32| {
        let k = i64::from(m - 1 + n);
        days_from_civil(y + k.div_euclid(12), (k.rem_euclid(12) + 1) as u32, 1)
    };
    Ok(match grain {
        "day" => start + 1,
        "week" => start + 7,
        "month" => months(1),
        "quarter" => months(3),
        "year" => days_from_civil(y + 1, 1, 1),
        g => return Err(EvalError::NotChecked(format!("time grain {g}"))),
    })
}

fn date_bucket(day: i64, grain: &str) -> Result<MetricValue, EvalError> {
    if grain == "hour" {
        return Err(EvalError::NotChecked("a date has no hours".into()));
    }
    Ok(MetricValue::Date(date_start(day, grain)?))
}

fn bucket_at(
    t: Instant,
    grain: &str,
    zone: &str,
    zones: Option<&dyn TimeZones>,
) -> Result<MetricValue, EvalError> {
    let offset = |secs: i64| offset_at(zones, zone, secs);
    Ok(if grain == "hour" {
        MetricValue::Timestamp(Instant {
            secs: hour_start(t.secs, offset)?,
            nanos: 0,
        })
    } else {
        let day = (t.secs + i64::from(offset(t.secs)?)).div_euclid(86_400);
        MetricValue::Date(date_start(day, grain)?)
    })
}

fn offset_at(zones: Option<&dyn TimeZones>, zone: &str, secs: i64) -> Result<i32, EvalError> {
    if zone == "UTC" {
        return Ok(0);
    }
    if let [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] = zone.as_bytes() {
        let (h, m) = (digits(&[*h1, *h2]), digits(&[*m1, *m2]));
        if let Some((h, m)) = h.zip(m).filter(|(h, m)| *m < 60 && h * 60 + m <= 14 * 60) {
            let o = (h * 3600 + m * 60) as i32;
            return Ok(if *sign == b'-' { -o } else { o });
        }
    }
    zones
        .and_then(|z| z.offset_at(zone, secs))
        .ok_or_else(|| EvalError::UnknownZone(zone.to_string()))
}

/// The start of the hour bucket holding `t`: the latest instant at or before `t` that is a
/// whole local hour or an offset change.
fn hour_start(t: i64, offset: impl Fn(i64) -> Result<i32, EvalError>) -> Result<i64, EvalError> {
    let now = offset(t)?;
    let whole = t - (t + i64::from(now)).rem_euclid(3_600);
    if offset(whole)? == now {
        // shortcut: two offset changes within one hour that cancel out are not seen; no zone has them
        return Ok(whole);
    }
    // the offset changed in (whole, t]: find the first second with today's offset
    let (mut lo, mut hi) = (whole, t);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if offset(mid)? == now {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Ok(hi)
}

/// The first day of the `grain` holding `day` (days since 1970-01-01).
fn date_start(day: i64, grain: &str) -> Result<i64, EvalError> {
    let (y, m, _) = civil_from_days(day);
    Ok(match grain {
        "day" => day,
        // 1970-01-01 was a Thursday; ISO weeks start on Monday
        "week" => day - (day + 3).rem_euclid(7),
        "month" => days_from_civil(y, m, 1),
        "quarter" => days_from_civil(y, (m - 1) / 3 * 3 + 1, 1),
        "year" => days_from_civil(y, 1, 1),
        g => return Err(EvalError::NotChecked(format!("time grain {g}"))),
    })
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's algorithm).
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(year, month, day)` of days since 1970-01-01.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn digits(s: &[u8]) -> Option<u32> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.iter().try_fold(0u32, |n, c| {
        n.checked_mul(10)?.checked_add(u32::from(c - b'0'))
    })
}

/// `YYYY-MM-DD`.
pub(crate) fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d) = (digits(&b[..4])?, digits(&b[5..7])?, digits(&b[8..])?);
    let y = i64::from(y);
    ((1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d))
        .then(|| days_from_civil(y, m, d))
}

/// RFC 3339 with `Z` or a `±HH:MM` offset (hours below 24); no leap second.
pub(crate) fn parse_timestamp(s: &str) -> Option<Instant> {
    let b = s.as_bytes();
    if b.len() < 20 || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let day = parse_date(s.get(..10)?)?;
    let (h, mi, se) = (
        digits(&b[11..13])?,
        digits(&b[14..16])?,
        digits(&b[17..19])?,
    );
    if h > 23 || mi > 59 || se > 59 {
        return None;
    }
    let mut rest = &b[19..];
    let mut nanos = 0u32;
    if rest.first() == Some(&b'.') {
        let n = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if !(1..=9).contains(&n) {
            return None;
        }
        nanos = digits(&rest[1..=n])? * 10u32.pow(9 - n as u32);
        rest = &rest[n + 1..];
    }
    let offset = match rest {
        [b'Z' | b'z'] => 0i64,
        [sign @ (b'+' | b'-'), oh1, oh2, b':', om1, om2] => {
            let (oh, om) = (digits(&[*oh1, *oh2])?, digits(&[*om1, *om2])?);
            if oh > 23 || om > 59 {
                return None;
            }
            let o = i64::from(oh * 3600 + om * 60);
            if *sign == b'-' {
                -o
            } else {
                o
            }
        }
        _ => return None,
    };
    let local = day * 86_400 + i64::from(h * 3600 + mi * 60 + se);
    Some(Instant {
        secs: local - offset,
        nanos,
    })
}

fn format_timestamp(t: &Instant) -> String {
    let (day, sod) = (t.secs.div_euclid(86_400), t.secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(day);
    let mut s = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        sod / 3600,
        sod / 60 % 60,
        sod % 60
    );
    if t.nanos > 0 {
        let frac = format!("{:09}", t.nanos);
        s.push('.');
        s.push_str(frac.trim_end_matches('0'));
    }
    s.push('Z');
    s
}

impl std::fmt::Display for MetricValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetricValue::Null => f.write_str("null"),
            MetricValue::Bool(b) => write!(f, "{b}"),
            MetricValue::Int(i) => write!(f, "{i}"),
            MetricValue::Decimal(d) => write!(f, "{d}"),
            MetricValue::Float(x) => write!(f, "{x}"),
            MetricValue::Text(t) => f.write_str(t),
            MetricValue::Date(d) => {
                let (y, m, dd) = civil_from_days(*d);
                write!(f, "{y:04}-{m:02}-{dd:02}")
            }
            MetricValue::Timestamp(t) => f.write_str(&format_timestamp(t)),
        }
    }
}

#[cfg(test)]
mod distinct_budget_tests {
    use super::*;

    /// Codex review: the budget counts the set's table as it is allocated, not a fixed 64 bytes
    /// a value — 897 integers grow the table to 2048 slots of 33 bytes (67 584), past 60 000.
    /// The refusal comes before the table grows: nothing past the budget is allocated.
    #[test]
    fn the_distinct_budget_counts_the_table_the_set_allocates() {
        let mut d = Distinct::default();
        for i in 0..897 {
            let before = d.seen.capacity();
            match d.add(MetricValue::Int(i), 60_000) {
                Ok(()) => continue,
                Err(EvalError::DistinctBudget) => {
                    assert_eq!(
                        d.seen.capacity(),
                        before,
                        "the table grew before the refusal"
                    );
                    return;
                }
                Err(_) => panic!("another error"),
            }
        }
        panic!("897 integers stayed within 60 000 bytes");
    }
}

#[cfg(test)]
mod rate_cache_tests {
    use super::*;

    /// Advisor review (C1b): with date bounds a rate depends only on the row's local day, so
    /// 1000 timestamped rows over four local days hold at most four cached rates, not one a row.
    #[test]
    fn date_bounded_rates_are_cached_by_day_not_by_row() {
        let mut fx = PropertyMap::new();
        for (k, v) in [
            ("from_currency", "EUR"),
            ("to_currency", "USD"),
            ("rate", "1.084500"),
            ("effective_from", "2026-01-01"),
        ] {
            fx.insert(k.into(), Value::Text(v.into()));
        }
        let tables = BTreeMap::from([("FxRate".to_string(), vec![fx])]);
        let env = EvalEnv {
            rate_tables: Some(&tables),
            ..EvalEnv::default()
        };
        let types = HashMap::new();
        let mut ev = Ev {
            types: &types,
            env: &env,
            zone: Some("-05:00"),
            time: Some(("Sale", "at")),
            rates: HashMap::new(),
            shapes: HashMap::new(),
            warnings: Vec::new(),
            counted: 0,
            contributed: 0,
            lookups: 0,
            used: Default::default(),
        };
        for i in 0..1000i64 {
            let secs = 1_768_478_400 + i * 259; // 2026-01-15T12:00Z on, about three days
            let mut p = PropertyMap::new();
            let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
            let hms = secs.rem_euclid(86_400);
            p.insert(
                "at".into(),
                Value::Text(format!(
                    "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
                    hms / 3600,
                    hms / 60 % 60,
                    hms % 60
                )),
            );
            let row = MetricRow::from([("Sale".to_string(), p)]);
            let r = ev.rate("FxRate", "EUR", "USD", None, Scope::Row(&row));
            assert!(r.is_ok(), "{r:?}");
        }
        // 259 s × 1000 spans 2026-01-15 07:00 to 2026-01-18 07:00 in -05:00: four local days
        assert!(ev.rates.len() <= 4, "{} cached rates", ev.rates.len());
    }
}
