//! PR 11 C5a: run a metric plan against the store.
//!
//! One snapshot is pinned before anything is listed, so every row read is of one moment. The
//! caller's property mask is checked against the plan before any read, rows are those the
//! caller may read in its tenant, joins follow the stored edges the plan names, and every group
//! is evaluated by `metric_eval` over rows built only from the columns the plan authorized.

use crate::knowledge::metric_eval::{EvalError, MetricValue};
use crate::knowledge::metric_plan::{Finding, MetricPlan};
use crate::knowledge::ontology::OntologyDef;
use crate::transaction::kernel::Kernel;
use crate::KError;
use crate::Subject;
use crate::Value;

/// Limits one metric query runs under. Each is a typed refusal naming the limit, never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Objects read: grain rows, join targets and rate rows together.
    pub max_rows_read: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_rows_read: 1_000_000,
        }
    }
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
    zones: Option<&dyn crate::knowledge::metric_eval::TimeZones>,
    limits: &Limits,
) -> Result<Answer, ExecError> {
    let _ = (k, subject, tenant, def, plan, zones, limits);
    Err(ExecError::Unsupported("not run yet"))
}
