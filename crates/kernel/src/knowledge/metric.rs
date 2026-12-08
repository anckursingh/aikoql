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
