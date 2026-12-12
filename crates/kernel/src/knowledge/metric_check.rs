//! The metric type checker.
//!
//! Every metric expression gets a [`SemType`]. The rules:
//! - units and currencies never mix: `+`, `-` and comparisons need equal tags; `*` takes at most
//!   one tag; `/` cancels equal tags and refuses a tag in the denominator alone;
//! - a float comes only from a float property or an explicit `cast`; it never meets another
//!   numeric kind without one;
//! - decimals keep an exact scale; precision is capped at 38 digits, as SQL engines do, and a
//!   value past it fails when computed. A declared precision or scale out of range, or a product
//!   needing more than 38 places, is refused here;
//! - aggregates skip nulls; any operand that may be null makes the result nullable; division may
//!   give null (by zero), and a literal zero divisor is reported;
//! - only `cast`, `time_bucket` and `convert_currency` may be called.
//!
//! Metrics are checked in dependency order, without recursion from one metric into another, so
//! a long chain of metrics never deepens the stack. Metrics in a cycle are left untyped.

use crate::knowledge::definitions::{MetricDef, OnEmpty, SemanticRef};
use crate::knowledge::metric::refused_shape;
use crate::knowledge::metric::{
    is_decimal, AggFunc, ArithOp, CmpOp, Kind, Lineage, Literal, MetricExpr, SemType,
};
use crate::knowledge::ontology::OntologyDef;
use crate::knowledge::validate::{has_property, lists_no_properties, nodes};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

const MAX_PRECISION: u32 = 38;
const DIV_MIN_SCALE: u32 = 6;
pub(crate) const TIME_GRAINS: [&str; 6] = ["hour", "day", "week", "month", "quarter", "year"];

/// What the checker found: codes per metric index, and the type of each metric that checked.
pub(crate) struct Checked {
    pub codes: Vec<(usize, &'static str)>,
    pub types: BTreeMap<String, SemType>,
    /// Indices of metrics on a cycle of metric references, or behind one.
    pub cyclic: BTreeSet<usize>,
}

/// The metrics' indices in dependency order (a metric after every metric it refers to), and the
/// indices left over because they sit on or behind a cycle.
pub(crate) fn dependency_order(metrics: &[MetricDef]) -> (Vec<usize>, BTreeSet<usize>) {
    order_of(&dependencies(metrics))
}

/// The most metrics one derived metric may nest, itself included.
pub const MAX_DERIVED_DEPTH: usize = 64;
/// The most plan nodes one metric may expand to (a part used twice counts twice).
pub const MAX_PLAN_NODES: usize = 256;

/// Per metric: how deep its references nest (1 for a metric over properties) and how many plan
/// nodes it expands to, each saturating; `None` on or behind a cycle. One pass in dependency
/// order, never recursion, so neither a long chain nor a wide sharing of parts costs more than
/// the references themselves.
pub(crate) fn derived_shape(metrics: &[MetricDef]) -> Vec<Option<(usize, usize)>> {
    let deps = dependencies(metrics);
    let (order, _) = order_of(&deps);
    let mut shape: Vec<Option<(usize, usize)>> = vec![None; metrics.len()];
    for i in order {
        let (mut depth, mut nodes) = (0usize, 1usize);
        for &d in &deps[i] {
            let (dd, dn) = shape[d].unwrap_or((0, 0));
            depth = depth.max(dd);
            nodes = nodes.saturating_add(dn);
        }
        shape[i] = Some((depth.saturating_add(1), nodes));
    }
    shape
}

/// Whether a metric of this shape nests or expands past what a plan may hold.
pub(crate) fn too_big(shape: Option<(usize, usize)>) -> bool {
    shape.is_some_and(|(depth, nodes)| depth > MAX_DERIVED_DEPTH || nodes > MAX_PLAN_NODES)
}

/// Each metric's references to other metrics, as indices.
fn dependencies(metrics: &[MetricDef]) -> Vec<BTreeSet<usize>> {
    let mut by_id: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, m) in metrics.iter().enumerate() {
        by_id.entry(m.id.as_str()).or_insert(i);
    }
    metrics
        .iter()
        .map(|m| {
            std::iter::once(&m.expression)
                .chain(m.filters.iter())
                .flat_map(nodes)
                .filter_map(|n| match n {
                    MetricExpr::Metric(id) => by_id.get(id.as_str()).copied(),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

fn order_of(deps: &[BTreeSet<usize>]) -> (Vec<usize>, BTreeSet<usize>) {
    let n = deps.len();
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut waiting: Vec<usize> = deps.iter().map(BTreeSet::len).collect();
    for (i, ds) in deps.iter().enumerate() {
        for &d in ds {
            users[d].push(i);
        }
    }
    let mut ready: VecDeque<usize> = (0..n).filter(|&i| waiting[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(i) = ready.pop_front() {
        order.push(i);
        for &u in &users[i] {
            waiting[u] -= 1;
            if waiting[u] == 0 {
                ready.push_back(u);
            }
        }
    }
    let left = (0..n).filter(|&i| waiting[i] > 0).collect();
    (order, left)
}

pub(crate) fn check(def: &OntologyDef) -> Checked {
    // metrics on a cycle are left untyped; the graph stage reports them
    let (order, cyclic) = dependency_order(&def.metrics);
    let mut out = Checked {
        codes: Vec::new(),
        types: BTreeMap::new(),
        cyclic,
    };
    let unlisted = lists_no_properties(def);
    for i in order {
        let m = &def.metrics[i];
        // what a save would refuse; an over-deep expression is never walked by recursion
        let refused: BTreeSet<&'static str> = std::iter::once(&m.expression)
            .chain(&m.filters)
            .flat_map(refused_shape)
            .collect();
        let too_deep = refused.contains("ONT-STRUCT-004");
        out.codes.extend(refused.into_iter().map(|c| (i, c)));
        if too_deep {
            continue;
        }
        let mut cx = Cx {
            def,
            metric: m,
            types: &out.types,
            codes: BTreeSet::new(),
            unlisted,
            record: None,
        };
        let t = cx.metric();
        out.codes.extend(cx.codes.into_iter().map(|c| (i, c)));
        if let Some(t) = t {
            out.types.entry(m.id.clone()).or_insert(t);
        }
    }
    out
}

/// A metric that checked without error: its definition, its type, and the type of every node
/// of its expression and filters, keyed by the node's address. `None` for a metric that is
/// missing, on or behind a cycle, or has any error but a literal zero divisor.
pub(crate) fn typed<'d>(
    def: &'d OntologyDef,
    id: &str,
) -> Option<(&'d MetricDef, SemType, HashMap<usize, SemType>)> {
    let checked = check(def);
    let i = def.metrics.iter().position(|m| m.id == id)?;
    let clean = !checked.cyclic.contains(&i)
        && checked
            .codes
            .iter()
            .all(|(j, c)| *j != i || *c == "ONT-METRIC-002");
    if !clean {
        return None;
    }
    let t = checked.types.get(id)?.clone();
    let m = &def.metrics[i];
    let mut cx = Cx {
        def,
        metric: m,
        types: &checked.types,
        codes: BTreeSet::new(),
        unlisted: lists_no_properties(def),
        record: Some(HashMap::new()),
    };
    cx.metric()?;
    Some((m, t, cx.record.unwrap_or_default()))
}

/// Where an expression sits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The metric's own expression, outside any aggregate: a value per grain.
    Metric,
    /// Inside an aggregate: a value per row.
    Row,
    /// A metric filter: a condition per row, with no aggregate in it.
    Filter,
}

struct Cx<'a> {
    def: &'a OntologyDef,
    metric: &'a MetricDef,
    types: &'a BTreeMap<String, SemType>,
    codes: BTreeSet<&'static str>,
    /// See `lists_no_properties`.
    unlisted: bool,
    /// When set, the type of every node that checked, by the node's address (the evaluator's).
    record: Option<HashMap<usize, SemType>>,
}

fn numeric(k: &Kind) -> bool {
    matches!(k, Kind::Int | Kind::Decimal { .. } | Kind::Float)
}

/// `(precision, scale)` of an exact numeric kind; an integer is 19 digits.
fn shape(k: &Kind) -> (u32, u32) {
    match k {
        Kind::Decimal { precision, scale } => (*precision, *scale),
        _ => (19, 0),
    }
}

fn dec(precision: u32, scale: u32) -> Kind {
    Kind::Decimal {
        precision: precision.min(MAX_PRECISION),
        scale,
    }
}

fn plain(kind: Kind, nullable: bool) -> SemType {
    SemType {
        kind,
        unit: None,
        currency: None,
        currency_property: None,
        nullable,
    }
}

/// `(unit, currency, currency_property)` of a type.
type Tags = (Option<String>, Option<String>, Option<(String, String)>);

fn tags(t: &SemType) -> Tags {
    (
        t.unit.clone(),
        t.currency.clone(),
        t.currency_property.clone(),
    )
}

/// What currency an amount is in, for comparing two amounts.
#[derive(PartialEq, Eq)]
enum Money<'a> {
    None,
    Fixed(&'a str),
    PerRow(&'a str, &'a str),
}

fn money(t: &SemType) -> Money<'_> {
    match (&t.currency, &t.currency_property) {
        (Some(c), _) => Money::Fixed(c),
        (None, Some((class, property))) => Money::PerRow(class, property),
        (None, None) => Money::None,
    }
}

/// Two amounts in different currencies met: a per-row currency needs a conversion first.
fn money_mismatch(l: &SemType, r: &SemType) -> &'static str {
    if l.currency_property.is_some() || r.currency_property.is_some() {
        "ONT-TYPE-012"
    } else {
        "ONT-TYPE-003"
    }
}

/// `(precision, scale)` of a decimal literal's text.
fn literal_shape(s: &str) -> (u32, u32) {
    let body = s.trim_start_matches('-');
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    let int_digits = int.trim_start_matches('0').len() as u32;
    let scale = frac.len() as u32;
    ((int_digits + scale).max(1), scale)
}

fn is_currency_code(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())
}

/// `UTC`, a `±HH:MM` offset up to 14 hours, or an `Area/Location` name.
pub(crate) fn is_timezone(tz: &str) -> bool {
    if tz == "UTC" {
        return true;
    }
    let b = tz.as_bytes();
    if b.len() == 6 && (b[0] == b'+' || b[0] == b'-') && b[3] == b':' {
        let h = tz[1..3].parse::<u32>().ok();
        let m = tz[4..6].parse::<u32>().ok();
        return tz[1..3].bytes().all(|c| c.is_ascii_digit())
            && tz[4..6].bytes().all(|c| c.is_ascii_digit())
            // real offsets run from -12:00 to +14:00; 14:00 itself is the limit
            && h.zip(m).is_some_and(|(h, m)| m < 60 && h * 60 + m <= 14 * 60);
    }
    let parts: Vec<&str> = tz.split('/').collect();
    tz.len() <= 64
        && parts.len() >= 2
        && parts.iter().all(|p| {
            p.bytes().next().is_some_and(|c| c.is_ascii_alphabetic())
                && p.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'+'))
        })
}

fn is_zero(e: &MetricExpr) -> bool {
    match e {
        MetricExpr::Literal {
            value: Literal::Int(0),
            ..
        } => true,
        MetricExpr::Literal {
            value: Literal::Decimal(s),
            ..
        } => s.bytes().all(|b| matches!(b, b'0' | b'.' | b'-')),
        _ => false,
    }
}

fn literal_text(e: &MetricExpr) -> Option<&str> {
    match e {
        MetricExpr::Literal {
            value: Literal::Text(s),
            unit: None,
            currency: None,
        } => Some(s),
        _ => None,
    }
}

impl Cx<'_> {
    fn no(&mut self, code: &'static str) -> Option<SemType> {
        self.codes.insert(code);
        None
    }

    fn metric(&mut self) -> Option<SemType> {
        let m = self.metric;
        if let Some(t) = &m.time {
            let timestamp = match &t.time {
                SemanticRef::Property { class, property } => {
                    has_property(self.def, self.unlisted, class, property)
                        && matches!(
                            self.property_kind(property),
                            Some(Kind::Timestamp | Kind::Date)
                        )
                }
                _ => false,
            };
            if !timestamp || !is_timezone(&t.timezone) {
                self.codes.insert("ONT-TYPE-008");
            }
        }
        for f in &m.filters {
            if let Some(t) = self.ty(f, Mode::Filter) {
                if !matches!(t.kind, Kind::Bool | Kind::Null) {
                    self.codes.insert("ONT-TYPE-009");
                }
            }
        }
        let t = self.ty(&m.expression, Mode::Metric)?;
        if m.on_empty == Some(OnEmpty::Zero) && !numeric(&t.kind) {
            return self.no("ONT-TYPE-011");
        }
        if let (Some(declared), Some(got)) = (&m.unit, &t.unit) {
            if declared != got {
                return self.no("ONT-TYPE-002");
            }
        }
        // a metric with any type error has no type
        let t = SemType {
            // an empty group gives null when that is what the metric declares
            nullable: t.nullable || m.on_empty == Some(OnEmpty::Null),
            ..t
        };
        self.codes
            .iter()
            .all(|c| *c == "ONT-METRIC-002")
            .then_some(t)
    }

    fn property_kind(&self, property: &str) -> Option<Kind> {
        let pd = self.def.property_defs.get(property)?;
        Some(match (pd.value_type.as_str(), pd.decimal) {
            ("Int" | "Float", Some((p, s))) => Kind::Decimal {
                precision: p,
                scale: s,
            },
            ("Int", None) => Kind::Int,
            ("Float", None) => Kind::Float,
            ("Text", _) => Kind::Text,
            ("Bool", _) => Kind::Bool,
            ("DateTime", _) => Kind::Timestamp,
            ("Date", _) => Kind::Date,
            _ => return None,
        })
    }

    fn ty(&mut self, e: &MetricExpr, mode: Mode) -> Option<SemType> {
        let t = self.ty_node(e, mode);
        if let (Some(record), Some(t)) = (self.record.as_mut(), &t) {
            record.insert(e as *const MetricExpr as usize, t.clone());
        }
        t
    }

    fn ty_node(&mut self, e: &MetricExpr, mode: Mode) -> Option<SemType> {
        match e {
            MetricExpr::Property { class, property } => {
                if mode == Mode::Metric {
                    return self.no("ONT-TYPE-010");
                }
                if !has_property(self.def, self.unlisted, class, property) {
                    return None; // reported by the structure stage
                }
                let pd = self.def.property_defs.get(property)?;
                let Some(kind) = self.property_kind(property) else {
                    return self.no("ONT-TYPE-001");
                };
                let tags = numeric(&kind);
                Some(SemType {
                    kind,
                    unit: pd.unit.clone().filter(|_| tags),
                    currency: pd.currency.clone().filter(|_| tags),
                    currency_property: pd
                        .currency_property
                        .clone()
                        .filter(|_| tags)
                        .map(|code| (class.clone(), code)),
                    nullable: pd.nullable || !pd.required,
                })
            }
            MetricExpr::Literal {
                value,
                unit,
                currency,
            } => {
                let kind = match value {
                    Literal::Null => Kind::Null,
                    Literal::Bool(_) => Kind::Bool,
                    // beyond 2^53 a JSON client (Studio) rounds it without a word
                    Literal::Int(n) if n.unsigned_abs() > 1 << 53 => {
                        return self.no("ONT-TYPE-005")
                    }
                    Literal::Int(_) => Kind::Int,
                    Literal::Decimal(s) => {
                        let (p, sc) = literal_shape(s);
                        if p > MAX_PRECISION || !is_decimal(s) {
                            return self.no("ONT-TYPE-005");
                        }
                        Kind::Decimal {
                            precision: p,
                            scale: sc,
                        }
                    }
                    Literal::Text(_) => Kind::Text,
                    Literal::Date(_) => Kind::Date,
                    Literal::Timestamp(_) => Kind::Timestamp,
                };
                let tagged = unit.is_some() || currency.is_some();
                if tagged && !numeric(&kind) {
                    return self.no("ONT-TYPE-001");
                }
                if currency.as_deref().is_some_and(|c| !is_currency_code(c)) {
                    return self.no("ONT-TYPE-001");
                }
                Some(SemType {
                    nullable: kind == Kind::Null,
                    kind,
                    unit: unit.clone(),
                    currency: currency.clone(),
                    currency_property: None,
                })
            }
            MetricExpr::Arith { op, left, right } => {
                let l = self.ty(left, mode);
                let r = self.ty(right, mode);
                let (l, r) = (l?, r?);
                if *op == ArithOp::Div && is_zero(right) {
                    self.codes.insert("ONT-METRIC-002");
                }
                self.arith(*op, l, r)
            }
            MetricExpr::Compare { op, left, right } => {
                let l = self.ty(left, mode);
                let r = self.ty(right, mode);
                let (l, r) = (l?, r?);
                self.compare(*op, &l, &r)
            }
            MetricExpr::And(args) | MetricExpr::Or(args) => {
                let mut nullable = false;
                let mut ok = true;
                for a in args {
                    match self.ty(a, mode) {
                        Some(t) if matches!(t.kind, Kind::Bool | Kind::Null) => {
                            nullable |= t.nullable
                        }
                        Some(_) => {
                            self.codes.insert("ONT-TYPE-009");
                            ok = false;
                        }
                        None => ok = false,
                    }
                }
                ok.then(|| plain(Kind::Bool, nullable))
            }
            MetricExpr::Not(a) => {
                let t = self.ty(a, mode)?;
                if !matches!(t.kind, Kind::Bool | Kind::Null) {
                    return self.no("ONT-TYPE-009");
                }
                Some(plain(Kind::Bool, t.nullable))
            }
            MetricExpr::If {
                cond,
                then,
                otherwise,
            } => {
                let c = self.ty(cond, mode);
                let a = self.ty(then, mode);
                let b = self.ty(otherwise, mode);
                let c = c?;
                if !matches!(c.kind, Kind::Bool | Kind::Null) {
                    return self.no("ONT-TYPE-009");
                }
                self.unify(a?, b?)
            }
            MetricExpr::Agg { func, arg, filter } => {
                if mode != Mode::Metric {
                    return self.no("ONT-TYPE-010");
                }
                if let Some(f) = filter {
                    if let Some(t) = self.ty(f, Mode::Row) {
                        if !matches!(t.kind, Kind::Bool | Kind::Null) {
                            self.codes.insert("ONT-TYPE-009");
                        }
                    }
                }
                let a = self.ty(arg, Mode::Row)?;
                self.aggregate(*func, a)
            }
            MetricExpr::Call { function, args } => self.call(function, args, mode),
            MetricExpr::Metric(id) => {
                if mode == Mode::Filter {
                    return self.no("ONT-TYPE-010");
                }
                // untyped: missing (structure stage), on a cycle (graph stage) or itself in error
                self.types.get(id).cloned()
            }
        }
    }

    /// The tags of a sum or comparison: equal on both sides, or one side the null literal.
    fn same_tags(&mut self, l: &SemType, r: &SemType) -> Option<Tags> {
        if l.kind == Kind::Null {
            return Some(tags(r));
        }
        if r.kind == Kind::Null {
            return Some(tags(l));
        }
        if l.unit != r.unit {
            return self.no("ONT-TYPE-002").map(|_| (None, None, None));
        }
        if money(l) != money(r) {
            return self.no(money_mismatch(l, r)).map(|_| (None, None, None));
        }
        Some(tags(l))
    }

    fn arith(&mut self, op: ArithOp, l: SemType, r: SemType) -> Option<SemType> {
        let nullable = l.nullable || r.nullable || op == ArithOp::Div;
        if l.kind == Kind::Null && r.kind == Kind::Null {
            return Some(plain(Kind::Null, true));
        }
        if l.kind == Kind::Null || r.kind == Kind::Null {
            let mut t = if l.kind == Kind::Null { r } else { l };
            if !numeric(&t.kind) {
                return self.no("ONT-TYPE-001");
            }
            t.nullable = true;
            if op == ArithOp::Div {
                t.kind = self.div_kind(&t.kind, &t.kind)?;
            }
            return Some(t);
        }
        if !numeric(&l.kind) || !numeric(&r.kind) {
            return self.no("ONT-TYPE-001");
        }
        if (l.kind == Kind::Float) != (r.kind == Kind::Float) {
            return self.no("ONT-TYPE-004");
        }
        let (unit, currency, currency_property) = match op {
            ArithOp::Add | ArithOp::Sub => self.same_tags(&l, &r)?,
            ArithOp::Mul => {
                if l.unit.is_some() && r.unit.is_some() {
                    return self.no("ONT-TYPE-002");
                }
                if money(&l) != Money::None && money(&r) != Money::None {
                    return self.no(money_mismatch(&l, &r));
                }
                let (lm, rm) = (money(&l) != Money::None, money(&r) != Money::None);
                let (_, lc, lp) = tags(&l);
                let (_, rc, rp) = tags(&r);
                let (currency, currency_property) = match (lm, rm) {
                    (true, _) => (lc, lp),
                    _ => (rc, rp),
                };
                (l.unit.or(r.unit), currency, currency_property)
            }
            ArithOp::Div => {
                let unit = match (l.unit.clone(), r.unit.clone()) {
                    (a, None) => a,
                    (Some(a), Some(b)) if a == b => None,
                    _ => return self.no("ONT-TYPE-002"),
                };
                // amount / plain keeps the currency; amount / amount of one currency is a ratio
                let (currency, currency_property) = match (money(&l), money(&r)) {
                    (_, Money::None) => (l.currency.clone(), l.currency_property.clone()),
                    (a, b) if a == b => (None, None),
                    _ => return self.no(money_mismatch(&l, &r)),
                };
                (unit, currency, currency_property)
            }
        };
        let kind = match op {
            _ if l.kind == Kind::Float => Kind::Float,
            ArithOp::Add | ArithOp::Sub | ArithOp::Mul
                if l.kind == Kind::Int && r.kind == Kind::Int =>
            {
                Kind::Int
            }
            ArithOp::Add | ArithOp::Sub => {
                let ((p1, s1), (p2, s2)) = (shape(&l.kind), shape(&r.kind));
                let s = s1.max(s2);
                dec((p1 - s1).max(p2 - s2) + s + 1, s)
            }
            ArithOp::Mul => {
                let ((p1, s1), (p2, s2)) = (shape(&l.kind), shape(&r.kind));
                if s1 + s2 > MAX_PRECISION {
                    return self.no("ONT-TYPE-005");
                }
                dec(p1 + p2, s1 + s2)
            }
            ArithOp::Div => self.div_kind(&l.kind, &r.kind)?,
        };
        Some(SemType {
            kind,
            unit,
            currency,
            currency_property,
            nullable,
        })
    }

    fn div_kind(&mut self, l: &Kind, r: &Kind) -> Option<Kind> {
        if *l == Kind::Float {
            return Some(Kind::Float);
        }
        let s = shape(l).1.max(shape(r).1).max(DIV_MIN_SCALE);
        Some(dec(MAX_PRECISION, s))
    }

    fn compare(&mut self, op: CmpOp, l: &SemType, r: &SemType) -> Option<SemType> {
        let nullable = l.nullable || r.nullable;
        let ok = if l.kind == Kind::Null || r.kind == Kind::Null {
            true
        } else if numeric(&l.kind) && numeric(&r.kind) {
            if (l.kind == Kind::Float) != (r.kind == Kind::Float) {
                return self.no("ONT-TYPE-004");
            }
            self.same_tags(l, r)?;
            true
        } else {
            match (&l.kind, &r.kind) {
                (Kind::Bool, Kind::Bool) => matches!(op, CmpOp::Eq | CmpOp::Ne),
                (a, b) => a == b && matches!(a, Kind::Text | Kind::Date | Kind::Timestamp),
            }
        };
        if !ok {
            return self.no("ONT-TYPE-001");
        }
        Some(plain(Kind::Bool, nullable))
    }

    fn unify(&mut self, a: SemType, b: SemType) -> Option<SemType> {
        let nullable = a.nullable || b.nullable;
        if a.kind == Kind::Null {
            return Some(SemType {
                nullable: true,
                ..b
            });
        }
        if b.kind == Kind::Null {
            return Some(SemType {
                nullable: true,
                ..a
            });
        }
        if numeric(&a.kind) && numeric(&b.kind) {
            if (a.kind == Kind::Float) != (b.kind == Kind::Float) {
                return self.no("ONT-TYPE-004");
            }
            let (unit, currency, currency_property) = self.same_tags(&a, &b)?;
            let kind = if a.kind == b.kind {
                a.kind
            } else {
                let ((p1, s1), (p2, s2)) = (shape(&a.kind), shape(&b.kind));
                let s = s1.max(s2);
                dec((p1 - s1).max(p2 - s2) + s, s)
            };
            return Some(SemType {
                kind,
                unit,
                currency,
                currency_property,
                nullable,
            });
        }
        if a.kind != b.kind {
            return self.no("ONT-TYPE-001");
        }
        Some(SemType { nullable, ..a })
    }

    fn aggregate(&mut self, func: AggFunc, a: SemType) -> Option<SemType> {
        let kind = match func {
            AggFunc::Count | AggFunc::CountDistinct => return Some(plain(Kind::Int, false)),
            // rows in several currencies never sum, average or range before a conversion
            _ if a.currency_property.is_some() => return self.no("ONT-TYPE-012"),
            _ if a.kind == Kind::Null => Kind::Null,
            AggFunc::Sum | AggFunc::Avg if !numeric(&a.kind) => return self.no("ONT-TYPE-001"),
            AggFunc::Sum => match a.kind {
                Kind::Decimal { scale, .. } => dec(MAX_PRECISION, scale),
                k => k,
            },
            AggFunc::Avg => match a.kind {
                Kind::Float => Kind::Float,
                k => dec(MAX_PRECISION, shape(&k).1.max(DIV_MIN_SCALE)),
            },
            AggFunc::Min | AggFunc::Max => match a.kind {
                Kind::Bool => return self.no("ONT-TYPE-001"),
                k => k,
            },
        };
        Some(SemType {
            kind,
            unit: a.unit,
            currency: a.currency,
            currency_property: None,
            nullable: true,
        })
    }

    fn call(&mut self, function: &str, args: &[MetricExpr], mode: Mode) -> Option<SemType> {
        match (function, args) {
            ("cast", [x, spec]) => {
                let Some(spec) = literal_text(spec) else {
                    return self.no("ONT-TYPE-006");
                };
                let to = match spec {
                    "int" => Kind::Int,
                    "float" => Kind::Float,
                    "text" => Kind::Text,
                    s => {
                        let Some(inner) =
                            s.strip_prefix("decimal(").and_then(|s| s.strip_suffix(')'))
                        else {
                            return self.no("ONT-TYPE-006");
                        };
                        let parsed = inner.split_once(',').and_then(|(p, s)| {
                            Some((p.trim().parse::<u32>().ok()?, s.trim().parse::<u32>().ok()?))
                        });
                        match parsed {
                            Some((p, s)) if (1..=MAX_PRECISION).contains(&p) && s <= p => {
                                Kind::Decimal {
                                    precision: p,
                                    scale: s,
                                }
                            }
                            Some(_) => return self.no("ONT-TYPE-005"),
                            None => return self.no("ONT-TYPE-006"),
                        }
                    }
                };
                let t = self.ty(x, mode)?;
                let from_ok = match (&t.kind, &to) {
                    (_, Kind::Text) => true,
                    (Kind::Null, _) => true,
                    (f, t) => (numeric(f) || *f == Kind::Text) && numeric(t),
                };
                if !from_ok {
                    return self.no("ONT-TYPE-001");
                }
                let keep = numeric(&t.kind) && numeric(&to);
                Some(SemType {
                    nullable: t.nullable || t.kind == Kind::Text,
                    unit: t.unit.filter(|_| keep),
                    currency: t.currency.filter(|_| keep),
                    currency_property: t.currency_property.filter(|_| keep),
                    kind: to,
                })
            }
            ("time_bucket", [grain, x]) => {
                let Some(grain) = literal_text(grain) else {
                    return self.no("ONT-TYPE-006");
                };
                let t = self.ty(x, mode)?;
                let zoned = self
                    .metric
                    .time
                    .as_ref()
                    .is_some_and(|t| is_timezone(&t.timezone));
                // a date buckets by day or coarser; it has no hours
                let bucketable =
                    t.kind == Kind::Timestamp || (t.kind == Kind::Date && grain != "hour");
                if !TIME_GRAINS.contains(&grain) || !bucketable || !zoned {
                    return self.no("ONT-TYPE-008");
                }
                let kind = if grain == "hour" {
                    Kind::Timestamp
                } else {
                    Kind::Date
                };
                Some(plain(kind, t.nullable))
            }
            ("convert_currency", [amount, code, table, rest @ ..]) if rest.len() <= 1 => {
                let (Some(code), Some(table)) = (literal_text(code), literal_text(table)) else {
                    return self.no("ONT-TYPE-006");
                };
                // a rate type is a literal text, named exactly when the table has the column
                let rate_type = match rest {
                    [] => None,
                    [k] => match literal_text(k) {
                        Some(k) if !k.trim().is_empty() => Some(k),
                        _ => return self.no("ONT-TYPE-007"),
                    },
                    _ => unreachable!("guarded"),
                };
                let column = |p: &str| has_property(self.def, self.unlisted, table, p);
                let typed =
                    column("rate_type") && self.property_kind("rate_type") == Some(Kind::Text);
                if typed != rate_type.is_some() {
                    return self.no("ONT-TYPE-007");
                }
                // a dated table picks by the row's local date: it needs the metric's time
                if column("effective_from") {
                    let date_or_ts = |p: &str| {
                        matches!(self.property_kind(p), Some(Kind::Date | Kind::Timestamp))
                    };
                    let timed = self
                        .metric
                        .time
                        .as_ref()
                        .is_some_and(|t| is_timezone(&t.timezone));
                    if !date_or_ts("effective_from")
                        || (column("effective_to") && !date_or_ts("effective_to"))
                        || !timed
                    {
                        return self.no("ONT-TYPE-007");
                    }
                }
                let t = self.ty(amount, mode)?;
                let rate_table = ["from_currency", "to_currency"].iter().all(|p| {
                    has_property(self.def, self.unlisted, table, p)
                        && self.property_kind(p) == Some(Kind::Text)
                }) && has_property(self.def, self.unlisted, table, "rate")
                    && self.property_kind("rate").is_some_and(|k| numeric(&k));
                if !numeric(&t.kind)
                    || (t.currency.is_none() && t.currency_property.is_none())
                    || !is_currency_code(code)
                    || !rate_table
                {
                    return self.no("ONT-TYPE-007");
                }
                let kind = match t.kind {
                    Kind::Float => Kind::Float,
                    k => dec(MAX_PRECISION, shape(&k).1.max(DIV_MIN_SCALE)),
                };
                Some(SemType {
                    kind,
                    unit: None,
                    currency: Some(code.to_string()),
                    currency_property: None,
                    nullable: true,
                })
            }
            _ => self.no("ONT-TYPE-006"),
        }
    }
}

/// The positions of the metrics whose lineage reads a property `hit` accepts. Each metric's own
/// reads are asked about once, and a hit spreads back along the references to it, so the cost is
/// linear in the definitions however long the chains. A repeated id resolves to its first metric,
/// as in [`lineage`].
pub(crate) fn metrics_reading<E>(
    def: &OntologyDef,
    mut hit: impl FnMut(&str, &str) -> Result<bool, E>,
) -> Result<BTreeSet<usize>, E> {
    let mut first: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, m) in def.metrics.iter().enumerate() {
        first.entry(m.id.as_str()).or_insert(i);
    }
    let mut referrers: Vec<Vec<usize>> = vec![Vec::new(); def.metrics.len()];
    let mut reads = vec![false; def.metrics.len()];
    let mut asked: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut answers: BTreeSet<(&str, &str)> = BTreeSet::new();
    for &i in first.values() {
        let m = &def.metrics[i];
        for n in std::iter::once(&m.expression)
            .chain(m.filters.iter())
            .flat_map(nodes)
        {
            match n {
                MetricExpr::Property { class, property } => {
                    let key = (class.as_str(), property.as_str());
                    if asked.insert(key) && hit(class, property)? {
                        answers.insert(key);
                    }
                    reads[i] |= answers.contains(&key);
                }
                MetricExpr::Metric(r) => {
                    if let Some(&j) = first.get(r.as_str()) {
                        referrers[j].push(i);
                    }
                }
                _ => {}
            }
        }
    }
    let mut stack: Vec<usize> = (0..reads.len()).filter(|&i| reads[i]).collect();
    while let Some(j) = stack.pop() {
        for &i in &referrers[j] {
            if !reads[i] {
                reads[i] = true;
                stack.push(i);
            }
        }
    }
    Ok((0..def.metrics.len())
        .filter(|&i| reads[first[def.metrics[i].id.as_str()]])
        .collect())
}

/// What metric `id` reads, through every metric it refers to; `None` if no metric has that id.
/// One walk over the reference graph, without recursion.
pub(crate) fn lineage(def: &OntologyDef, id: &str) -> Option<Lineage> {
    let mut by_id: BTreeMap<&str, &MetricDef> = BTreeMap::new();
    for m in &def.metrics {
        by_id.entry(m.id.as_str()).or_insert(m);
    }
    let start = *by_id.get(id)?;
    let mut out = Lineage::default();
    let mut seen: BTreeSet<&str> = BTreeSet::from([id]);
    let mut stack = vec![start];
    while let Some(m) = stack.pop() {
        for n in std::iter::once(&m.expression)
            .chain(m.filters.iter())
            .flat_map(nodes)
        {
            match n {
                MetricExpr::Property { class, property } => {
                    out.properties.insert((class.clone(), property.clone()));
                }
                MetricExpr::Metric(r) => {
                    if let Some(next) = by_id.get(r.as_str()) {
                        out.metrics.insert(r.clone());
                        if seen.insert(r.as_str()) {
                            stack.push(next);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Some(out)
}
