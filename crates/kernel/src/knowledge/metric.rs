//! The metric expression: a closed, typed AST. No SQL, no user functions, no I/O.
//!
//! A metric is written as a tree of these nodes, stored as nested maps (`{"op": ...}`). The set of
//! nodes and of callable functions is fixed here; anything else is refused.

/// Arithmetic operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// Comparison operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Aggregate functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    Sum,
    Count,
    CountDistinct,
    Min,
    Max,
    Avg,
}

/// A typed constant. Decimal, date and timestamp keep the text they were written as.
#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    /// `-?digits[.digits]`; its precision and scale are those of the text.
    Decimal(String),
    Text(String),
    /// `YYYY-MM-DD`.
    Date(String),
    /// RFC 3339 with `Z` or an offset.
    Timestamp(String),
}

/// One node of a metric expression.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricExpr {
    /// `class.property` of the metric's imported objects.
    Property {
        class: String,
        property: String,
    },
    /// A constant, optionally tagged with a unit or a currency code.
    Literal {
        value: Literal,
        unit: Option<String>,
        currency: Option<String>,
    },
    Arith {
        op: ArithOp,
        left: Box<MetricExpr>,
        right: Box<MetricExpr>,
    },
    Compare {
        op: CmpOp,
        left: Box<MetricExpr>,
        right: Box<MetricExpr>,
    },
    And(Vec<MetricExpr>),
    Or(Vec<MetricExpr>),
    Not(Box<MetricExpr>),
    /// `CASE WHEN cond THEN then ELSE otherwise END`.
    If {
        cond: Box<MetricExpr>,
        then: Box<MetricExpr>,
        otherwise: Box<MetricExpr>,
    },
    /// An aggregate over `arg`, counting only rows where `filter` holds.
    Agg {
        func: AggFunc,
        arg: Box<MetricExpr>,
        filter: Option<Box<MetricExpr>>,
    },
    /// One of the approved functions, by name; the checker refuses any other name.
    Call {
        function: String,
        args: Vec<MetricExpr>,
    },
    /// Another metric of the same ontology, by id.
    Metric(String),
}

/// The deepest expression a stored metric may hold.
pub const MAX_EXPR_DEPTH: usize = 64;
/// The most nodes one stored expression may hold.
pub const MAX_EXPR_NODES: usize = 4096;

// ---- stored form ------------------------------------------------------------------------------

use crate::knowledge::kom::Value;
use std::collections::BTreeMap;

/// Why a stored expression was refused. The text names keys and value kinds, never a stored value.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExprError {
    /// The expression is malformed.
    Malformed(String),
    /// It is deeper than [`MAX_EXPR_DEPTH`] or larger than [`MAX_EXPR_NODES`].
    TooLarge,
}

impl ArithOp {
    pub fn as_str(self) -> &'static str {
        match self {
            ArithOp::Add => "add",
            ArithOp::Sub => "sub",
            ArithOp::Mul => "mul",
            ArithOp::Div => "div",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [ArithOp::Add, ArithOp::Sub, ArithOp::Mul, ArithOp::Div]
            .into_iter()
            .find(|o| o.as_str() == s)
    }
}

impl CmpOp {
    pub fn as_str(self) -> &'static str {
        match self {
            CmpOp::Eq => "eq",
            CmpOp::Ne => "ne",
            CmpOp::Lt => "lt",
            CmpOp::Le => "le",
            CmpOp::Gt => "gt",
            CmpOp::Ge => "ge",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        use CmpOp::*;
        [Eq, Ne, Lt, Le, Gt, Ge]
            .into_iter()
            .find(|o| o.as_str() == s)
    }
}

impl AggFunc {
    pub fn as_str(self) -> &'static str {
        match self {
            AggFunc::Sum => "sum",
            AggFunc::Count => "count",
            AggFunc::CountDistinct => "count_distinct",
            AggFunc::Min => "min",
            AggFunc::Max => "max",
            AggFunc::Avg => "avg",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        use AggFunc::*;
        [Sum, Count, CountDistinct, Min, Max, Avg]
            .into_iter()
            .find(|o| o.as_str() == s)
    }
}

/// Whether `s` is a decimal literal: `-?digits[.digits]`, at most 40 characters.
pub(crate) fn is_decimal(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    let (int, frac) = match body.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (body, None),
    };
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    s.len() <= 40 && digits(int) && frac.is_none_or(digits)
}

fn days_in(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        _ => 0,
    }
}

fn num(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// Whether `s` is a calendar date `YYYY-MM-DD`.
pub(crate) fn is_date(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    match (p.as_slice(), s.len()) {
        ([y, mo, d], 10) if y.len() == 4 && mo.len() == 2 && d.len() == 2 => {
            match (num(y), num(mo), num(d)) {
                (Some(y), Some(mo), Some(d)) => d >= 1 && d <= days_in(y, mo),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Whether `s` is an RFC 3339 timestamp with `Z` or a `±HH:MM` offset.
pub(crate) fn is_timestamp(s: &str) -> bool {
    // RFC 3339 is ASCII; checking first also keeps the byte-offset split below on a char boundary
    if !s.is_ascii() {
        return false;
    }
    let Some((date, rest)) = s.split_once('T') else {
        return false;
    };
    let (time, zone) = if let Some(t) = rest.strip_suffix('Z') {
        (t, None)
    } else if rest.len() > 6 {
        let (t, z) = rest.split_at(rest.len() - 6);
        (t, Some(z))
    } else {
        return false;
    };
    let hms = |t: &str| -> bool {
        let (t, frac) = match t.split_once('.') {
            Some((t, f)) => (t, Some(f)),
            None => (t, None),
        };
        let p: Vec<&str> = t.split(':').collect();
        frac.is_none_or(|f| (1..=9).contains(&f.len()) && num(f).is_some())
            && matches!(p.as_slice(), [h, m, sec]
                if h.len() == 2 && m.len() == 2 && sec.len() == 2
                && num(h).is_some_and(|h| h < 24)
                && num(m).is_some_and(|m| m < 60)
                && num(sec).is_some_and(|s| s < 60))
    };
    is_date(date)
        && hms(time)
        && zone.is_none_or(|z| {
            let b = z.as_bytes();
            (b[0] == b'+' || b[0] == b'-')
                && b[3] == b':'
                && num(&z[1..3]).is_some_and(|h| h < 24)
                && num(&z[4..6]).is_some_and(|m| m < 60)
        })
}

fn map_of(v: &Value) -> Result<&BTreeMap<String, Value>, ExprError> {
    match v {
        Value::Map(m) => Ok(m),
        _ => Err(ExprError::Malformed(
            "an expression node is not a map".into(),
        )),
    }
}

fn text_key(m: &BTreeMap<String, Value>, key: &str) -> Result<String, ExprError> {
    match m.get(key) {
        Some(Value::Text(s)) => Ok(s.clone()),
        _ => Err(ExprError::Malformed(format!(
            "an expression node's {key} is missing or not text"
        ))),
    }
}

fn only(m: &BTreeMap<String, Value>, known: &[&str]) -> Result<(), ExprError> {
    if m.keys().all(|k| known.contains(&k.as_str())) {
        Ok(())
    } else {
        Err(ExprError::Malformed(
            "an expression node has an unknown key".into(),
        ))
    }
}

/// The codes the decoder would refuse an expression built in memory with, found without
/// recursing: `ONT-STRUCT-004` past the depth or node cap (the walk stops there), and
/// `ONT-STRUCT-003` for an `and` or `or` with no operands.
pub(crate) fn refused_shape(e: &MetricExpr) -> Vec<&'static str> {
    let mut codes = Vec::new();
    let mut stack = vec![(e, 1usize)];
    let mut count = 0usize;
    let mut empty = false;
    while let Some((n, depth)) = stack.pop() {
        count += 1;
        if depth > MAX_EXPR_DEPTH || count > MAX_EXPR_NODES {
            codes.push("ONT-STRUCT-004");
            break;
        }
        let d = depth + 1;
        match n {
            MetricExpr::Property { .. } | MetricExpr::Literal { .. } | MetricExpr::Metric(_) => {}
            MetricExpr::Arith { left, right, .. } | MetricExpr::Compare { left, right, .. } => {
                stack.push((left, d));
                stack.push((right, d));
            }
            MetricExpr::And(xs) | MetricExpr::Or(xs) => {
                empty |= xs.is_empty();
                stack.extend(xs.iter().map(|x| (x, d)));
            }
            MetricExpr::Not(x) => stack.push((x, d)),
            MetricExpr::If {
                cond,
                then,
                otherwise,
            } => {
                stack.push((cond, d));
                stack.push((then, d));
                stack.push((otherwise, d));
            }
            MetricExpr::Agg { arg, filter, .. } => {
                stack.push((arg, d));
                if let Some(f) = filter {
                    stack.push((f, d));
                }
            }
            MetricExpr::Call { args, .. } => stack.extend(args.iter().map(|x| (x, d))),
        }
    }
    if empty {
        codes.push("ONT-STRUCT-003");
    }
    codes
}

/// Decode one stored expression, refusing it before recursing past the depth or node cap.
pub(crate) fn decode_expr(v: &Value) -> Result<MetricExpr, ExprError> {
    let mut nodes = 0usize;
    decode_node(v, 1, &mut nodes)
}

fn decode_node(v: &Value, depth: usize, nodes: &mut usize) -> Result<MetricExpr, ExprError> {
    *nodes += 1;
    if depth > MAX_EXPR_DEPTH || *nodes > MAX_EXPR_NODES {
        return Err(ExprError::TooLarge);
    }
    let m = map_of(v)?;
    let op = text_key(m, "op")?;
    let child = |key: &str, nodes: &mut usize| -> Result<Box<MetricExpr>, ExprError> {
        let c = m.get(key).ok_or_else(|| {
            ExprError::Malformed(format!("an expression node is missing its {key}"))
        })?;
        decode_node(c, depth + 1, nodes).map(Box::new)
    };
    let children = |key: &str, nodes: &mut usize| -> Result<Vec<MetricExpr>, ExprError> {
        match m.get(key) {
            Some(Value::List(l)) if !l.is_empty() => {
                l.iter().map(|c| decode_node(c, depth + 1, nodes)).collect()
            }
            Some(Value::List(_)) if key == "args" && op == "call" => Ok(vec![]),
            _ => Err(ExprError::Malformed(format!(
                "an expression node's {key} is missing or not a non-empty list"
            ))),
        }
    };
    let e = match op.as_str() {
        "property" => {
            only(m, &["op", "class", "property"])?;
            MetricExpr::Property {
                class: text_key(m, "class")?,
                property: text_key(m, "property")?,
            }
        }
        "literal" => {
            only(m, &["op", "type", "value", "unit", "currency"])?;
            let ty = text_key(m, "type")?;
            let bad = || ExprError::Malformed(format!("a {ty} literal's value is malformed"));
            let value = match (ty.as_str(), m.get("value")) {
                ("null", None) => Literal::Null,
                ("bool", Some(Value::Bool(b))) => Literal::Bool(*b),
                ("int", Some(Value::Int(n))) => Literal::Int(*n),
                ("decimal", Some(Value::Text(s))) if is_decimal(s) => Literal::Decimal(s.clone()),
                ("text", Some(Value::Text(s))) => Literal::Text(s.clone()),
                ("date", Some(Value::Text(s))) if is_date(s) => Literal::Date(s.clone()),
                ("timestamp", Some(Value::Text(s))) if is_timestamp(s) => {
                    Literal::Timestamp(s.clone())
                }
                ("null" | "bool" | "int" | "decimal" | "text" | "date" | "timestamp", _) => {
                    return Err(bad())
                }
                _ => return Err(ExprError::Malformed("a literal has an unknown type".into())),
            };
            let tag = |key: &str| match m.get(key) {
                None => Ok(None),
                Some(Value::Text(s)) => Ok(Some(s.clone())),
                Some(_) => Err(ExprError::Malformed(format!(
                    "a literal's {key} is not text"
                ))),
            };
            MetricExpr::Literal {
                value,
                unit: tag("unit")?,
                currency: tag("currency")?,
            }
        }
        "and" | "or" => {
            only(m, &["op", "args"])?;
            let args = children("args", nodes)?;
            if op == "and" {
                MetricExpr::And(args)
            } else {
                MetricExpr::Or(args)
            }
        }
        "not" => {
            only(m, &["op", "arg"])?;
            MetricExpr::Not(child("arg", nodes)?)
        }
        "if" => {
            only(m, &["op", "cond", "then", "else"])?;
            MetricExpr::If {
                cond: child("cond", nodes)?,
                then: child("then", nodes)?,
                otherwise: child("else", nodes)?,
            }
        }
        "call" => {
            only(m, &["op", "function", "args"])?;
            MetricExpr::Call {
                function: text_key(m, "function")?,
                args: children("args", nodes)?,
            }
        }
        "metric" => {
            only(m, &["op", "id"])?;
            MetricExpr::Metric(text_key(m, "id")?)
        }
        o => {
            if let Some(op) = ArithOp::parse(o) {
                only(m, &["op", "left", "right"])?;
                MetricExpr::Arith {
                    op,
                    left: child("left", nodes)?,
                    right: child("right", nodes)?,
                }
            } else if let Some(op) = CmpOp::parse(o) {
                only(m, &["op", "left", "right"])?;
                MetricExpr::Compare {
                    op,
                    left: child("left", nodes)?,
                    right: child("right", nodes)?,
                }
            } else if let Some(func) = AggFunc::parse(o) {
                only(m, &["op", "arg", "filter"])?;
                let filter = match m.get("filter") {
                    None => None,
                    Some(_) => Some(child("filter", nodes)?),
                };
                MetricExpr::Agg {
                    func,
                    arg: child("arg", nodes)?,
                    filter,
                }
            } else {
                return Err(ExprError::Malformed(
                    "an expression node has an unknown op".into(),
                ));
            }
        }
    };
    Ok(e)
}

impl MetricExpr {
    /// The stored form: nested maps keyed by `op`.
    pub fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        let mut put = |k: &str, v: Value| {
            m.insert(k.to_string(), v);
        };
        let text = |s: &str| Value::Text(s.to_string());
        match self {
            MetricExpr::Property { class, property } => {
                put("op", text("property"));
                put("class", text(class));
                put("property", text(property));
            }
            MetricExpr::Literal {
                value,
                unit,
                currency,
            } => {
                put("op", text("literal"));
                let (ty, v) = match value {
                    Literal::Null => ("null", None),
                    Literal::Bool(b) => ("bool", Some(Value::Bool(*b))),
                    Literal::Int(n) => ("int", Some(Value::Int(*n))),
                    Literal::Decimal(s) => ("decimal", Some(text(s))),
                    Literal::Text(s) => ("text", Some(text(s))),
                    Literal::Date(s) => ("date", Some(text(s))),
                    Literal::Timestamp(s) => ("timestamp", Some(text(s))),
                };
                put("type", text(ty));
                if let Some(v) = v {
                    put("value", v);
                }
                if let Some(u) = unit {
                    put("unit", text(u));
                }
                if let Some(c) = currency {
                    put("currency", text(c));
                }
            }
            MetricExpr::Arith { op, left, right } => {
                put("op", text(op.as_str()));
                put("left", left.to_value());
                put("right", right.to_value());
            }
            MetricExpr::Compare { op, left, right } => {
                put("op", text(op.as_str()));
                put("left", left.to_value());
                put("right", right.to_value());
            }
            MetricExpr::And(args) | MetricExpr::Or(args) => {
                let op = if matches!(self, MetricExpr::And(_)) {
                    "and"
                } else {
                    "or"
                };
                put("op", text(op));
                put(
                    "args",
                    Value::List(args.iter().map(Self::to_value).collect()),
                );
            }
            MetricExpr::Not(arg) => {
                put("op", text("not"));
                put("arg", arg.to_value());
            }
            MetricExpr::If {
                cond,
                then,
                otherwise,
            } => {
                put("op", text("if"));
                put("cond", cond.to_value());
                put("then", then.to_value());
                put("else", otherwise.to_value());
            }
            MetricExpr::Agg { func, arg, filter } => {
                put("op", text(func.as_str()));
                put("arg", arg.to_value());
                if let Some(f) = filter {
                    put("filter", f.to_value());
                }
            }
            MetricExpr::Call { function, args } => {
                put("op", text("call"));
                put("function", text(function));
                put(
                    "args",
                    Value::List(args.iter().map(Self::to_value).collect()),
                );
            }
            MetricExpr::Metric(id) => {
                put("op", text("metric"));
                put("id", text(id));
            }
        }
        Value::Map(m)
    }
}

// ---- types ------------------------------------------------------------------------------------

/// The kind of value an expression gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Int,
    /// Exactly `precision` digits, `scale` of them after the point; precision is at most 38.
    Decimal {
        precision: u32,
        scale: u32,
    },
    /// Only from a float property or an explicit cast.
    Float,
    Text,
    Bool,
    Date,
    /// A point in time; time zones apply when it is bucketed.
    Timestamp,
    /// The null literal, before it meets a typed operand.
    Null,
}

/// What an expression gives: its kind, unit or currency, and whether it may be null.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemType {
    pub kind: Kind,
    pub unit: Option<String>,
    /// The ISO 4217 code of a fixed-currency amount.
    pub currency: Option<String>,
    /// `(class, property)` of the Text property holding each row's code, for an amount whose
    /// currency varies by row. Never set together with `currency`.
    pub currency_property: Option<(String, String)>,
    pub nullable: bool,
}

/// What a metric reads: the `(class, property)` pairs and metric ids, through every metric it
/// refers to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lineage {
    pub properties: std::collections::BTreeSet<(String, String)>,
    pub metrics: std::collections::BTreeSet<String>,
}
